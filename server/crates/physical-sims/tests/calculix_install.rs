//! A real install of CalculiX from conda-forge into a temporary store: resolve, download, link, smoke check, receipt,
//! uninstall. It needs the network and takes minutes, so it is ignored by default. Run it with
//! `cargo test -p physical-sims -- --ignored --nocapture`.

use physical_sims::{Catalog, InstallOpts, Status, Store, install, status, uninstall, verify};
use std::time::Instant;

#[tokio::test]
#[ignore = "downloads CalculiX from conda-forge; needs the network"]
async fn calculix_installs_checks_and_uninstalls() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("sims"));
    let entry = Catalog::builtin().unwrap().get("calculix").unwrap().clone();

    let started = Instant::now();
    let receipt = install(&store, &entry, InstallOpts::default(), |p| {
        eprintln!(
            "progress: {:?} packages {}/{} bytes {}/{}",
            p.phase, p.packages_done, p.packages_total, p.bytes_done, p.bytes_total
        );
    })
    .await
    .expect("install calculix");
    eprintln!("install took {:.1} s", started.elapsed().as_secs_f64());
    eprintln!("packages: {}", receipt.packages.len());
    eprintln!("size: {} bytes", receipt.size_bytes);
    eprintln!("check output:\n{}", receipt.check_output);

    assert!(matches!(
        status(&store, &entry).status,
        Status::Installed { .. }
    ));
    assert!(receipt.check_output.contains("2.24"));
    let output = verify(&store, &entry).await.expect("verify calculix");
    assert!(output.contains("2.24"));

    uninstall(&store, &entry).expect("uninstall calculix");
    assert_eq!(status(&store, &entry).status, Status::NotInstalled);
}
