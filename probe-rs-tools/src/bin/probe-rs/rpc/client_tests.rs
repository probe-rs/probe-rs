use std::io::Write;

#[cfg(feature = "remote")]
use probe_rs_rpc::{RpcResult, file::FileAccess};
#[cfg(feature = "remote")]
use probe_rs_rpc_client::ResolvedUpload;
use probe_rs_rpc_client::RpcClient;
use tempfile::NamedTempFile;

use std::sync::Arc;

use crate::rpc::functions::{HostFiles, ProbeAccess, RpcApp};
use crate::rpc::probe_broker::ProbeBroker;

#[tokio::test]
async fn local_resolve_upload_tracks_content_changes() {
    let (_server, tx, rx) = RpcApp::create_server(
        16,
        ProbeAccess::All,
        Arc::new(ProbeBroker::new()),
        HostFiles::Allow,
    );
    let client = RpcClient::new_local_from_wire(tx, rx);

    let mut file = NamedTempFile::new().unwrap();
    write!(file, "v1").unwrap();
    let path = file.path().to_path_buf();

    let first = client.resolve_upload(&path).await.unwrap();
    write!(file, "v2").unwrap();
    let second = client.resolve_upload(&path).await.unwrap();

    assert_ne!(first.content_hash, second.content_hash);
    assert_eq!(first.remote_path, second.remote_path);
}

#[cfg(feature = "remote")]
#[tokio::test]
async fn a_changed_file_replaces_its_upload() {
    /// Opens every path, to look at the files of the server.
    struct AnyFile;
    impl FileAccess for AnyFile {
        fn check(&self, _path: &str) -> RpcResult<()> {
            Ok(())
        }
    }
    let contents = |upload: &ResolvedUpload| {
        std::fs::read_to_string(upload.server_path().checked(&AnyFile).unwrap())
    };

    let (server, tx, rx) = RpcApp::create_server(
        16,
        ProbeAccess::All,
        Arc::new(ProbeBroker::new()),
        HostFiles::Deny,
    );
    let handle = tokio::spawn(async move { server.run().await });
    let client = RpcClient::new_from_wire(tx, rx);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("firmware.elf");

    std::fs::write(&path, "v1").unwrap();
    let first = client.resolve_upload(&path).await.unwrap();
    let again = client.resolve_upload(&path).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(contents(&first).unwrap(), "v1");

    std::fs::write(&path, "v2").unwrap();
    let second = client.resolve_upload(&path).await.unwrap();
    assert_eq!(contents(&second).unwrap(), "v2");
    assert!(contents(&first).is_err(), "the server kept the old upload");

    drop(client);
    let _ = handle.await;
}

#[tokio::test]
async fn local_server_schema_matches_the_client() {
    let (server, tx, rx) = RpcApp::create_server(
        16,
        ProbeAccess::All,
        Arc::new(ProbeBroker::new()),
        HostFiles::Allow,
    );
    let handle = tokio::spawn(async move { server.run().await });
    let client = RpcClient::new_local_from_wire(tx, rx);

    client
        .check_compatibility()
        .await
        .expect("the in-process server must match the client schema");

    drop(client);
    let _ = handle.await;
}
