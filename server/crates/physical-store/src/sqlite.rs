//! The SQLite-backed [`EventStore`].
//!
//! One writer connection behind a mutex (SQLite has a single writer anyway) and, for file databases, a separate
//! read connection so readers do not queue behind appends (WAL lets them run side by side). In-memory databases
//! are private to their connection, so they use the one connection for both.
//!
//! All database work runs on `spawn_blocking`. Rows are broadcast while the writer lock is still held, so the
//! broadcast order always equals `seq` order.

use crate::{EventStore, Result, StoreError};
use async_trait::async_trait;
use physical_types::event::{Event, StoredEvent};
use physical_types::{StreamId, Ts};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::broadcast;

/// Version of the table layout, kept in `PRAGMA user_version`. A database with a higher number was written by a
/// newer build and is refused. There are no migrations: a layout change would be a new version that only ever adds.
const SCHEMA_VERSION: i64 = 1;

/// How many rows a slow subscriber may lag behind before it gets `RecvError::Lagged`.
const BROADCAST_CAPACITY: usize = 1024;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events (
    seq    INTEGER PRIMARY KEY AUTOINCREMENT,
    ts     INTEGER NOT NULL,
    stream TEXT    NOT NULL,
    type   TEXT    NOT NULL,
    v      INTEGER NOT NULL,
    data   TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS events_stream_seq ON events (stream, seq);
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
BEGIN SELECT RAISE(ABORT, 'the event log is append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
BEGIN SELECT RAISE(ABORT, 'the event log is append-only'); END;
";

const SELECT_COLUMNS: &str = "SELECT seq, ts, stream, type, v, data FROM events";

fn db_err(e: rusqlite::Error) -> StoreError {
    StoreError::Other(format!("sqlite: {e}"))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding the lock leaves the connection usable: an unfinished transaction rolls back on drop.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Inner {
    writer: Mutex<Connection>,
    /// `None` for in-memory databases, which cannot be shared between connections.
    reader: Option<Mutex<Connection>>,
    tx: broadcast::Sender<StoredEvent>,
}

/// The event log in a SQLite file (WAL mode). Cheap to clone; clones share the same connections and broadcast.
#[derive(Clone)]
pub struct SqliteEventStore {
    inner: Arc<Inner>,
}

impl SqliteEventStore {
    /// Open (creating if needed) the database at `path`. The parent directory must exist. Blocking.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let writer = Connection::open(path).map_err(db_err)?;
        configure(&writer)?;
        let mode: String = writer
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .map_err(db_err)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::Other(format!(
                "could not enable WAL mode (got {mode:?})"
            )));
        }
        init_schema(&writer)?;

        let reader = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_err)?;
        configure(&reader)?;
        Ok(Self::from_connections(writer, Some(reader)))
    }

    /// A private in-memory database, for tests and throwaway runs. Blocking.
    pub fn open_in_memory() -> Result<Self> {
        let writer = Connection::open_in_memory().map_err(db_err)?;
        configure(&writer)?;
        init_schema(&writer)?;
        Ok(Self::from_connections(writer, None))
    }

    fn from_connections(writer: Connection, reader: Option<Connection>) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(Inner {
                writer: Mutex::new(writer),
                reader: reader.map(Mutex::new),
                tx,
            }),
        }
    }

    async fn blocking<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Inner) -> Result<T> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || f(&inner))
            .await
            .map_err(|e| StoreError::Other(format!("store task failed: {e}")))?
    }
}

fn configure(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT).map_err(db_err)
}

fn init_schema(conn: &Connection) -> Result<()> {
    let found: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(db_err)?;
    if found > SCHEMA_VERSION {
        return Err(StoreError::Other(format!(
            "database schema version {found} is newer than this build supports ({SCHEMA_VERSION})"
        )));
    }
    if found < SCHEMA_VERSION {
        // Only ever creates; nothing existing is altered or rewritten.
        conn.execute_batch(&format!(
            "BEGIN; {SCHEMA} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
        ))
        .map_err(db_err)?;
    }
    Ok(())
}

/// One event ready to insert.
struct NewRow {
    type_name: String,
    v: u32,
    data: String,
    event: Event,
}

fn prepare_row(event: Event) -> Result<NewRow> {
    let type_name = event.type_name();
    if type_name.is_empty() {
        return Err(StoreError::Other("event has no type name".into()));
    }
    // `Event::version` is 1 for everything it can write; an `Unknown` event keeps the version it was read with.
    let v = match &event {
        Event::Unknown { v, .. } => *v,
        other => other.version(),
    };
    let data = serde_json::to_string(&event.to_json())
        .map_err(|e| StoreError::Other(format!("encode event: {e}")))?;
    Ok(NewRow {
        type_name,
        v,
        data,
        event,
    })
}

struct RawRow {
    seq: i64,
    ts: i64,
    stream: String,
    type_name: String,
    v: i64,
    data: String,
}

fn raw_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok(RawRow {
        seq: r.get(0)?,
        ts: r.get(1)?,
        stream: r.get(2)?,
        type_name: r.get(3)?,
        v: r.get(4)?,
        data: r.get(5)?,
    })
}

/// Turn a stored row into a [`StoredEvent`]. Event types this build does not know become `Event::Unknown`.
/// A stream key this build does not know cannot be represented by `StreamId`, so that row is skipped with a warning
/// (it stays in the log).
fn decode_row(raw: RawRow) -> Result<Option<StoredEvent>> {
    let Some(stream) = StreamId::from_key(&raw.stream) else {
        tracing::warn!(seq = raw.seq, stream = %raw.stream, "skipping event with unknown stream key");
        return Ok(None);
    };
    let v = u32::try_from(raw.v)
        .map_err(|_| StoreError::Other(format!("row {}: bad version {}", raw.seq, raw.v)))?;
    let data: serde_json::Value = serde_json::from_str(&raw.data)
        .map_err(|e| StoreError::Other(format!("row {}: invalid JSON body: {e}", raw.seq)))?;
    Ok(Some(StoredEvent {
        seq: raw.seq,
        ts: Ts(raw.ts),
        stream,
        event: Event::decode(&raw.type_name, v, data),
    }))
}

fn query_raw(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<RawRow>> {
    let mut stmt = conn.prepare_cached(sql).map_err(db_err)?;
    let rows = stmt
        .query_map(params, raw_row)
        .map_err(db_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db_err)?;
    Ok(rows)
}

fn decode_rows(rows: Vec<RawRow>) -> Result<Vec<StoredEvent>> {
    let mut out = Vec::with_capacity(rows.len());
    for raw in rows {
        if let Some(e) = decode_row(raw)? {
            out.push(e);
        }
    }
    Ok(out)
}

impl Inner {
    fn with_reader<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        match &self.reader {
            Some(r) => f(&lock(r)),
            None => f(&lock(&self.writer)),
        }
    }
}

#[async_trait]
impl EventStore for SqliteEventStore {
    async fn append(&self, stream: &StreamId, events: Vec<Event>) -> Result<Vec<StoredEvent>> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let rows = events
            .into_iter()
            .map(prepare_row)
            .collect::<Result<Vec<_>>>()?;
        let key = stream.key();
        let stream = stream.clone();
        let ts = Ts::now();
        self.blocking(move |inner| {
            let mut conn = lock(&inner.writer);
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let mut stored = Vec::with_capacity(rows.len());
            {
                let mut insert = tx
                    .prepare_cached(
                        "INSERT INTO events (ts, stream, type, v, data) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .map_err(db_err)?;
                for row in rows {
                    insert
                        .execute(params![ts.0, key, row.type_name, row.v, row.data])
                        .map_err(db_err)?;
                    stored.push(StoredEvent {
                        seq: tx.last_insert_rowid(),
                        ts,
                        stream: stream.clone(),
                        event: row.event,
                    });
                }
            }
            tx.commit().map_err(db_err)?;
            // Still holding the writer lock, so subscribers see rows in `seq` order. No receivers is fine.
            for s in &stored {
                let _ = inner.tx.send(s.clone());
            }
            Ok(stored)
        })
        .await
    }

    async fn read_stream(&self, stream: &StreamId, after_seq: i64) -> Result<Vec<StoredEvent>> {
        let key = stream.key();
        self.blocking(move |inner| {
            inner.with_reader(|conn| {
                let sql = format!("{SELECT_COLUMNS} WHERE stream = ?1 AND seq > ?2 ORDER BY seq");
                decode_rows(query_raw(conn, &sql, params![key, after_seq])?)
            })
        })
        .await
    }

    async fn read_all(&self, after_seq: i64, limit: usize) -> Result<Vec<StoredEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.blocking(move |inner| {
            inner.with_reader(|conn| {
                let sql = format!("{SELECT_COLUMNS} WHERE seq > ?1 ORDER BY seq LIMIT ?2");
                let mut cursor = after_seq;
                let mut out = Vec::new();
                loop {
                    let remaining = limit - out.len();
                    let batch_limit = i64::try_from(remaining).unwrap_or(i64::MAX);
                    let raw = query_raw(conn, &sql, params![cursor, batch_limit])?;
                    let fetched = raw.len() as i64;
                    let last = raw.last().map(|r| r.seq);
                    out.extend(decode_rows(raw)?);
                    // A page made only of skipped rows (unknown stream keys) must not look like the end of the log.
                    if out.len() >= limit || fetched < batch_limit {
                        return Ok(out);
                    }
                    match last {
                        Some(seq) => cursor = seq,
                        None => return Ok(out),
                    }
                }
            })
        })
        .await
    }

    async fn head_seq(&self) -> Result<i64> {
        self.blocking(|inner| {
            inner.with_reader(|conn| {
                conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
                    .map_err(db_err)
            })
        })
        .await
    }

    fn subscribe(&self) -> broadcast::Receiver<StoredEvent> {
        self.inner.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use physical_types::{DeviceId, SpoolId};
    use std::collections::BTreeSet;

    fn spool_removed() -> Event {
        Event::SpoolRemoved {
            spool_id: SpoolId::new(),
        }
    }

    /// An event that carries a text, so a test can tell rows apart when it reads them back.
    fn tagged(text: &str) -> Event {
        Event::SpoolRemoved {
            spool_id: SpoolId::from(text),
        }
    }

    #[tokio::test]
    async fn append_assigns_gap_free_seq_and_reads_back() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        assert_eq!(store.head_seq().await.unwrap(), 0);

        let a = StreamId::Device(DeviceId::new());
        let b = StreamId::Server;
        let first = store
            .append(&a, vec![tagged("1"), spool_removed()])
            .await
            .unwrap();
        let second = store
            .append(
                &b,
                vec![Event::ServerStarted {
                    version: "0".into(),
                }],
            )
            .await
            .unwrap();
        let third = store.append(&a, vec![spool_removed()]).await.unwrap();

        assert_eq!(first.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(second[0].seq, 3);
        assert_eq!(third[0].seq, 4);
        assert_eq!(first[0].stream, a);
        assert!(first[0].ts.0 > 0);
        assert_eq!(store.head_seq().await.unwrap(), 4);

        let stream_a = store.read_stream(&a, 0).await.unwrap();
        assert_eq!(
            stream_a.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert_eq!(stream_a[0], first[0]);
        let after = store.read_stream(&a, 2).await.unwrap();
        assert_eq!(after.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![4]);
        assert!(store.read_stream(&b, 3).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn read_all_orders_filters_and_limits() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        let a = StreamId::Server;
        let b = StreamId::Spool(SpoolId::new());
        for i in 0..5 {
            let s = if i % 2 == 0 { &a } else { &b };
            store.append(s, vec![spool_removed()]).await.unwrap();
        }
        let all = store.read_all(0, 100).await.unwrap();
        assert_eq!(
            all.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(all[1].stream, b);

        let page = store.read_all(1, 2).await.unwrap();
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
        let rest = store.read_all(3, 100).await.unwrap();
        assert_eq!(rest.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![4, 5]);
        assert!(store.read_all(5, 10).await.unwrap().is_empty());
        assert!(store.read_all(0, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn empty_append_is_a_no_op() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        assert!(
            store
                .append(&StreamId::Server, vec![])
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.head_seq().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn append_is_atomic_and_leaves_no_seq_gap() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        store
            .append(&StreamId::Server, vec![spool_removed()])
            .await
            .unwrap();

        // Make the second insert of a batch fail: a row with a NULL-violating value cannot be built through the
        // API, so use a trigger that rejects one particular event type.
        {
            let conn = lock(&store.inner.writer);
            conn.execute_batch(
                "CREATE TRIGGER reject_device_removed BEFORE INSERT ON events
                 WHEN NEW.type = 'device_removed'
                 BEGIN SELECT RAISE(ABORT, 'rejected'); END;",
            )
            .unwrap();
        }
        let bad = vec![
            spool_removed(),
            Event::DeviceRemoved {
                device_id: "dev_1".into(),
            },
        ];
        assert!(store.append(&StreamId::Server, bad).await.is_err());
        assert_eq!(store.head_seq().await.unwrap(), 1);
        assert_eq!(store.read_all(0, 10).await.unwrap().len(), 1);

        // The failed batch consumed no seq numbers and nothing was broadcast for it.
        let mut rx = store.subscribe();
        let ok = store
            .append(&StreamId::Server, vec![spool_removed()])
            .await
            .unwrap();
        assert_eq!(ok[0].seq, 2);
        assert_eq!(rx.recv().await.unwrap().seq, 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_appends_are_gap_free_and_unique() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteEventStore::open(dir.path().join("e.sqlite")).unwrap();
        let mut rx = store.subscribe();

        let tasks = 24;
        let per_task = 10;
        let mut handles = Vec::new();
        for t in 0..tasks {
            let store = store.clone();
            handles.push(tokio::spawn(async move {
                let stream = StreamId::Device(DeviceId::from(format!("dev_{t}")));
                let mut seqs = Vec::new();
                for i in 0..per_task {
                    let stored = store
                        .append(&stream, vec![tagged(&i.to_string())])
                        .await
                        .unwrap();
                    seqs.push(stored[0].seq);
                }
                seqs
            }));
        }
        let mut seen = BTreeSet::new();
        for h in handles {
            for seq in h.await.unwrap() {
                assert!(seen.insert(seq), "duplicate seq {seq}");
            }
        }
        let total = (tasks * per_task) as i64;
        assert_eq!(
            seen.into_iter().collect::<Vec<_>>(),
            (1..=total).collect::<Vec<_>>()
        );
        assert_eq!(store.head_seq().await.unwrap(), total);

        // Broadcast delivered every row, in seq order.
        for expected in 1..=total {
            assert_eq!(rx.recv().await.unwrap().seq, expected);
        }
        // Per-stream order is append order.
        let s = store
            .read_stream(&StreamId::Device(DeviceId::from("dev_3")), 0)
            .await
            .unwrap();
        let texts: Vec<_> = s
            .iter()
            .map(|e| match &e.event {
                Event::SpoolRemoved { spool_id } => spool_id.to_string(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            (0..per_task).map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn broadcast_delivers_appended_rows() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        let mut rx1 = store.subscribe();
        let mut rx2 = store.subscribe();
        let stored = store
            .append(
                &StreamId::Server,
                vec![
                    Event::ServerStarted {
                        version: "1".into(),
                    },
                    spool_removed(),
                ],
            )
            .await
            .unwrap();
        for rx in [&mut rx1, &mut rx2] {
            assert_eq!(rx.recv().await.unwrap(), stored[0]);
            assert_eq!(rx.recv().await.unwrap(), stored[1]);
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn unknown_event_types_are_kept_and_read_back_verbatim() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        let body =
            serde_json::json!({"type": "from_the_future", "x": [1, 2, {"y": null}], "z": "ü"});
        // A row a newer build wrote, inserted behind the API's back.
        {
            let conn = lock(&store.inner.writer);
            conn.execute(
                "INSERT INTO events (ts, stream, type, v, data) VALUES (5, 'server', 'from_the_future', 3, ?1)",
                params![body.to_string()],
            )
            .unwrap();
        }
        let rows = store.read_all(0, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        match &rows[0].event {
            Event::Unknown { type_name, v, data } => {
                assert_eq!(type_name, "from_the_future");
                assert_eq!(*v, 3);
                assert_eq!(data, &body);
            }
            other => panic!("expected Unknown, got {other:?}"),
        }

        // Appending an Unknown event writes it back unchanged, with its own version.
        let again = store
            .append(&StreamId::Server, vec![rows[0].event.clone()])
            .await
            .unwrap();
        let read = store.read_stream(&StreamId::Server, 1).await.unwrap();
        assert_eq!(read, again);
        assert_eq!(read[0].event.to_json(), body);
        let (ty, v): (String, i64) = lock(&store.inner.writer)
            .query_row("SELECT type, v FROM events WHERE seq = 2", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((ty.as_str(), v), ("from_the_future", 3));
    }

    #[tokio::test]
    async fn rows_with_unknown_stream_keys_are_skipped_not_fatal() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        lock(&store.inner.writer)
            .execute(
                "INSERT INTO events (ts, stream, type, v, data) VALUES (1, 'gizmo:1', 'x', 1, '{}')",
                [],
            )
            .unwrap();
        store
            .append(&StreamId::Server, vec![spool_removed()])
            .await
            .unwrap();
        // limit 1: the first page is only the skipped row, but the read still reaches the next one.
        let rows = store.read_all(0, 1).await.unwrap();
        assert_eq!(rows.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2]);
        assert_eq!(store.head_seq().await.unwrap(), 2);

        // Mixed page with a skipped row still fills up to `limit` when more rows follow.
        lock(&store.inner.writer)
            .execute(
                "INSERT INTO events (ts, stream, type, v, data) VALUES (3, 'gizmo:2', 'x', 1, '{}')",
                [],
            )
            .unwrap();
        store
            .append(&StreamId::Server, vec![spool_removed(), spool_removed()])
            .await
            .unwrap();
        let page = store.read_all(0, 2).await.unwrap();
        assert_eq!(page.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 4]);
    }

    #[tokio::test]
    async fn rows_cannot_be_updated_or_deleted() {
        let store = SqliteEventStore::open_in_memory().unwrap();
        store
            .append(&StreamId::Server, vec![spool_removed()])
            .await
            .unwrap();
        let conn = lock(&store.inner.writer);
        assert!(conn.execute("UPDATE events SET ts = 0", []).is_err());
        assert!(conn.execute("DELETE FROM events", []).is_err());
    }

    #[tokio::test]
    async fn log_replays_after_reopening_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.sqlite");
        let stream = StreamId::Device(DeviceId::new());
        let stored = {
            let store = SqliteEventStore::open(&path).unwrap();
            store
                .append(&stream, vec![tagged("a"), tagged("b")])
                .await
                .unwrap()
        };
        let store = SqliteEventStore::open(&path).unwrap();
        assert_eq!(store.head_seq().await.unwrap(), 2);
        assert_eq!(store.read_stream(&stream, 0).await.unwrap(), stored);
        assert_eq!(store.read_all(0, 10).await.unwrap(), stored);
        // New appends continue the sequence.
        let next = store.append(&stream, vec![spool_removed()]).await.unwrap();
        assert_eq!(next[0].seq, 3);
    }

    #[tokio::test]
    async fn file_database_uses_wal_and_schema_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.sqlite");
        let store = SqliteEventStore::open(&path).unwrap();
        let conn = lock(&store.inner.writer);
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[test]
    fn newer_schema_versions_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.sqlite");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA user_version = 99;").unwrap();
        }
        let err = SqliteEventStore::open(&path).err().expect("must refuse");
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[tokio::test]
    async fn readers_see_rows_while_the_file_store_is_open() {
        // Reads use their own connection; make sure a fresh append is visible to it (WAL snapshot per read).
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteEventStore::open(dir.path().join("e.sqlite")).unwrap();
        for i in 1..=3 {
            store
                .append(&StreamId::Server, vec![spool_removed()])
                .await
                .unwrap();
            assert_eq!(store.head_seq().await.unwrap(), i);
            assert_eq!(store.read_all(0, 10).await.unwrap().len(), i as usize);
        }
    }
}
