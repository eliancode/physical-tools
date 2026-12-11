//! The printer's built-in camera: one JPEG frame cut out of its MJPEG stream.
//!
//! The CC2 serves a `multipart/x-mixed-replace` stream on port 8080 (found by probing the real printer on
//! 2026-12-07; any path answers, `/?action=snapshot` is the conventional one). It needs no login. Each part has a
//! `Content-Length`, so the first frame is read exactly and the connection is closed. Nothing is stored.

use bytes::Bytes;
use physical_device::DeviceError;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A frame is 640x360 (about 35 KB); anything past this is not a camera frame.
const MAX_FRAME: usize = 4 * 1024 * 1024;
/// How much to read looking for the first frame's start before giving up.
const MAX_HEAD: usize = 16 * 1024;

fn unreachable(host: &str, port: u16, why: impl std::fmt::Display) -> DeviceError {
    DeviceError::Unreachable(format!("camera at {host}:{port}: {why}"))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The `Content-Length` of the part whose header ends at `head_end`, if it has one.
fn part_length(head: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(head).to_ascii_lowercase();
    text.lines()
        .rev()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
}

/// Read one JPEG from the camera of the printer at `host:port`.
pub(crate) async fn grab_jpeg(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<Bytes, DeviceError> {
    tokio::time::timeout(timeout, grab(host, port))
        .await
        .map_err(|_| unreachable(host, port, "no frame arrived in time"))?
}

async fn grab(host: &str, port: u16) -> Result<Bytes, DeviceError> {
    let mut stream = TcpStream::connect((host, port))
        .await
        .map_err(|e| unreachable(host, port, e.kind()))?;
    let request = format!(
        "GET /?action=snapshot HTTP/1.0\r\nHost: {host}\r\nAccept: image/jpeg\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| unreachable(host, port, e.kind()))?;

    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = [0u8; 16 * 1024];
    // Where the first JPEG would start, and how long it is once the part header says so.
    let mut start: Option<usize> = None;
    let mut want: Option<usize> = None;
    loop {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| unreachable(host, port, e.kind()))?;
        if n == 0 {
            // The stream ended: accept a frame only if it is complete.
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_FRAME + MAX_HEAD {
            return Err(DeviceError::Other(
                "the camera sent more than a frame without ending it".into(),
            ));
        }
        if start.is_none() {
            if buf.len() >= 12 && !buf.starts_with(b"HTTP/") {
                return Err(DeviceError::Other(
                    "the camera port did not answer with HTTP".into(),
                ));
            }
            // The first JPEG starts with FF D8 FF, after the HTTP header and the part header.
            start = find(&buf, &[0xFF, 0xD8, 0xFF]);
            if let Some(s) = start {
                want = part_length(&buf[..s]);
            } else if buf.len() > MAX_HEAD {
                return Err(DeviceError::Other(
                    "the camera did not send an image".into(),
                ));
            }
        }
        if let Some(s) = start {
            let frame = &buf[s..];
            match want {
                Some(len) if frame.len() >= len => return finish(&frame[..len]),
                None => {
                    if let Some(end) = find(frame, &[0xFF, 0xD9]) {
                        return finish(&frame[..end + 2]);
                    }
                }
                _ => {}
            }
        }
    }
    Err(DeviceError::Other(
        "the camera stream ended before a whole frame arrived".into(),
    ))
}

fn finish(frame: &[u8]) -> Result<Bytes, DeviceError> {
    if frame.len() > MAX_FRAME {
        return Err(DeviceError::Other("the camera frame is too large".into()));
    }
    if !frame.starts_with(&[0xFF, 0xD8]) || !frame.ends_with(&[0xFF, 0xD9]) {
        return Err(DeviceError::Other(
            "the camera frame is not a complete JPEG".into(),
        ));
    }
    Ok(Bytes::copy_from_slice(frame))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// A tiny stand-in JPEG: SOI, a marker, EOI.
    fn jpeg() -> Vec<u8> {
        vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x04, 1, 2, 0xFF, 0xD9]
    }

    async fn serve(body: Vec<u8>, hold_open: bool) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut req = [0u8; 512];
            let _ = s.read(&mut req).await;
            let _ = s.write_all(&body).await;
            if hold_open {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        port
    }

    fn stream(frame: &[u8], with_length: bool) -> Vec<u8> {
        let mut b = b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\n\r\n--frame\r\nContent-Type: image/jpeg\r\n".to_vec();
        if with_length {
            b.extend(format!("Content-Length: {}\r\n", frame.len()).bytes());
        }
        b.extend(b"\r\n");
        b.extend(frame);
        b.extend(b"\r\n--frame\r\nContent-Type: image/jpeg\r\n\r\n\xFF\xD8\xFF"); // the next frame, cut off
        b
    }

    #[tokio::test]
    async fn reads_the_first_frame_of_a_stream_that_never_ends() {
        let port = serve(stream(&jpeg(), true), true).await;
        let got = grab_jpeg("127.0.0.1", port, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(got.as_ref(), jpeg().as_slice());
    }

    #[tokio::test]
    async fn reads_a_frame_without_a_content_length() {
        let port = serve(stream(&jpeg(), false), true).await;
        let got = grab_jpeg("127.0.0.1", port, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(got.as_ref(), jpeg().as_slice());
    }

    #[test]
    fn part_length_uses_last_content_length_header() {
        let head =
            b"HTTP/1.1 200 OK\r\nContent-Length: 99999\r\n\r\n--frame\r\nContent-Length: 10\r\n\r\n";
        assert_eq!(part_length(head), Some(10));
    }

    #[tokio::test]
    async fn a_stream_that_stops_mid_frame_is_an_error_not_a_broken_image() {
        let mut body = stream(&jpeg(), true);
        body.truncate(body.iter().position(|&b| b == 0xD8).unwrap() + 4);
        let port = serve(body, false).await;
        let err = grab_jpeg("127.0.0.1", port, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("whole frame"), "{err}");
    }

    #[tokio::test]
    async fn something_that_is_not_http_is_refused() {
        let port = serve(b"SSH-2.0-OpenSSH_9.0\r\n".to_vec(), true).await;
        let err = grab_jpeg("127.0.0.1", port, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("HTTP"), "{err}");
    }

    #[tokio::test]
    async fn a_silent_camera_times_out() {
        let port = serve(Vec::new(), true).await;
        let err = grab_jpeg("127.0.0.1", port, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(matches!(err, DeviceError::Unreachable(_)), "{err}");
    }

    #[tokio::test]
    async fn a_closed_port_is_unreachable() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let err = grab_jpeg("127.0.0.1", port, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(matches!(err, DeviceError::Unreachable(_)), "{err}");
    }
}
