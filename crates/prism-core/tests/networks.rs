//! Downloads through the networks chosen in the settings, with the whole download manager.

use std::time::Duration;

use prism_core::manager::{Core, CoreOptions, NewItem, StartMode};
use prism_core::model::Status;
use prism_testserver::{ServerConfig, TestServer, expected_sha256, sha256_hex};

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..3000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out: {what}");
}

/// The networks chosen in the settings reach a download, also one that is running, and the details
/// show them. One that isn't connected doesn't stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chosen_networks_reach_new_and_running_downloads() {
    let server = TestServer::start(ServerConfig::default()).await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let core = Core::start(CoreOptions {
        data_dir: tmp.path().join("data"),
        ipc: false,
        clipboard: false,
    })
    .await
    .unwrap();
    core.update_settings(&serde_json::json!({
        "downloads": {"defaultDir": tmp.path().join("dl"), "useCategoryFolders": false},
        "antivirus": {"enabled": false},
    }))
    .unwrap();
    let choose = |enabled: bool, id: &str| {
        core.update_settings(&serde_json::json!({"connection": {"networks": {
            "enabled": enabled,
            "chosen": [{"id": id, "name": "Phone", "kind": "mobile"}],
        }}}))
        .unwrap();
    };
    choose(true, "not-here");
    let size = 24 << 20;
    let url = server.url(&format!("/file/data.bin?size={size}&seed=11&throttle=1M"));
    let items = core
        .add_items(
            vec![NewItem {
                url,
                ..Default::default()
            }],
            StartMode::Now,
        )
        .unwrap();
    let id = &items[0].id;
    until("it runs", || core.item(id).unwrap().downloaded > 1 << 20).await;
    let networks = || core.item_details(id).unwrap().networks;
    assert_eq!(networks().len(), 1);
    assert_eq!(networks()[0].id, "not-here");
    assert_eq!(networks()[0].name, "Phone");
    assert_eq!(
        networks()[0].state,
        prism_engine::NetworkState::NotConnected
    );

    choose(true, "another");
    assert_eq!(networks()[0].id, "another");
    choose(false, "another");
    assert!(networks().is_empty());

    until("it is done", || {
        let item = core.item(id).unwrap();
        assert_ne!(item.status, Status::Failed, "{:?}", item.error);
        item.status == Status::Completed
    })
    .await;
    let data = std::fs::read(core.item(id).unwrap().path()).unwrap();
    assert_eq!(sha256_hex(&data), expected_sha256(11, size));
    assert!(networks().is_empty());
}
