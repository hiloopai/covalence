#![cfg(unix)]

mod fixture;

use std::time::Duration;

use covalence_app_acp::{
    Process,
    protocol::{Client, schema::ProtocolVersion, v1::schema::InitializeRequest},
};

#[tokio::test]
async fn a_client_negotiates_acp_directly_over_child_pipes() {
    let agent = Process(fixture::agent());
    let result = Client.v1().connect_with(agent, async |cx| {
        let hello = cx
            .send_request(InitializeRequest::new(ProtocolVersion::V1))
            .block_task()
            .await?;
        assert_eq!(hello.protocol_version, ProtocolVersion::V1);
        Ok(())
    });
    tokio::time::timeout(Duration::from_secs(10), result)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn an_agent_can_save_its_work_after_the_client_leaves() {
    let directory = tempfile::tempdir().unwrap();
    let saved = directory.path().join("saved");
    let script = format!("while read -r _; do :; done; echo > {}", saved.display());
    let agent = Process(fixture::sh(&script));
    let left = Client.v1().connect_with(agent, async |_| Ok(()));
    tokio::time::timeout(Duration::from_secs(10), left)
        .await
        .unwrap()
        .unwrap();
    assert!(saved.exists());
}
