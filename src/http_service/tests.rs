use std::{path::PathBuf, time::Duration};

use super::{view::*, *};

fn device(name: &str, addr: &str) -> DeviceEntry {
    DeviceEntry {
        name: name.into(),
        addr: addr.into(),
        display_addr: String::new(),
        firmware: String::new(),
        location: String::new(),
        online: true,
        auth_status: crate::state::AuthStatus::Unknown,
        manual: false,
        credentials: None,
        endpoint: String::new(),
        clone_of: None,
    }
}

#[test]
fn ids_come_from_names_and_fall_back_to_addresses() {
    let ids = device_ids(&[
        ("Front Door", "http://192.0.2.10/onvif/device_service"),
        // The same name twice: both get their address.
        ("IPC-2431", "http://192.0.2.11/onvif/device_service"),
        ("IPC-2431", "http://192.0.2.12:8080/onvif/device_service"),
        // No ASCII letter or digit in the name.
        ("大門", "http://192.0.2.13/onvif/device_service"),
        ("", "https://[2001:db8::7]/onvif/device_service"),
    ]);
    assert_eq!(
        ids,
        [
            "front-door",
            "ipc-2431-192-0-2-11",
            "ipc-2431-192-0-2-12-8080",
            "camera-192-0-2-13",
            "camera-2001-db8-7",
        ]
    );
}

#[test]
fn ids_do_not_depend_on_the_order_of_the_list() {
    // Same name and same host: only a number can tell them apart.
    let one = ("Gate", "http://192.0.2.20/onvif/a");
    let two = ("Gate", "http://192.0.2.20/onvif/b");
    let other = ("gate-192-0-2-20", "http://192.0.2.21/onvif/device_service");
    let forward = device_ids(&[one, two, other]);
    let backward = device_ids(&[other, two, one]);
    assert_eq!(
        forward,
        ["gate-192-0-2-20", "gate-192-0-2-20-2", "gate-192-0-2-20-3"]
    );
    assert_eq!(
        backward,
        ["gate-192-0-2-20-3", "gate-192-0-2-20-2", "gate-192-0-2-20"]
    );
}

#[test]
fn every_id_is_one_the_cli_accepts() {
    let long = "x".repeat(200);
    let devices = [
        ("-- weird --", "http://192.0.2.30/onvif"),
        ("ÄÖÜ", "not a url"),
        ("", ""),
        ("", ""),
        (long.as_str(), "http://192.0.2.31/onvif"),
        ("UPPER_case 9", "http://192.0.2.32/onvif"),
    ];
    let ids = device_ids(&devices);
    for id in &ids {
        let mut bytes = id.bytes();
        let first = bytes.next().expect("an ID is not empty");
        assert!(first.is_ascii_lowercase() || first.is_ascii_digit(), "{id}");
        assert!(
            bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
            "{id}"
        );
        assert!(!id.ends_with('-'), "{id}");
    }
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
    assert_eq!(ids[5], "upper-case-9");
}

#[test]
fn the_document_holds_each_camera_with_the_login_oxdm_would_use() {
    let mut own = device(" Gate 41 ", "http://192.0.2.41/onvif/device_service");
    own.credentials = Some(Credentials {
        username: " operator-42 ".into(),
        password: "secret-43".into(),
    });
    let shared = device("", "http://192.0.2.44/onvif/device_service");
    let mut open = device("Yard", "http://192.0.2.45/onvif/device_service");
    // A user name without a password is no login for the CLI.
    open.credentials = Some(Credentials {
        username: "viewer-46".into(),
        password: String::new(),
    });
    let global = Credentials {
        username: "admin-47".into(),
        password: "global-48".into(),
    };
    let list = cameras(&[own, shared, open], |device| {
        device.credentials.clone().unwrap_or_else(|| global.clone())
    });
    let document: serde_json::Value = serde_json::from_str(&cameras_document(&list)).unwrap();
    assert_eq!(
        document,
        serde_json::json!({"schema_version": 1, "devices": [
            {"id": "gate-41", "name": "Gate 41", "target": "http://192.0.2.41/onvif/device_service",
             "username": "operator-42", "password": "secret-43"},
            {"id": "camera-192-0-2-44", "target": "http://192.0.2.44/onvif/device_service",
             "username": "admin-47", "password": "global-48"},
            {"id": "yard", "name": "Yard", "target": "http://192.0.2.45/onvif/device_service"},
        ]})
    );
    // One line: the CLI reads the first line only.
    assert!(!cameras_document(&list).contains('\n'));
}

#[test]
fn a_token_is_made_once_and_replaced_on_request() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profile").join("token");
    let token = load_or_create_token(&path).unwrap();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), token);
    assert_eq!(load_or_create_token(&path).unwrap(), token);

    let replaced = replace_token(&path).unwrap();
    assert_ne!(replaced, token);
    assert_eq!(load_or_create_token(&path).unwrap(), replaced);

    // A file the CLI would refuse is replaced, not handed over.
    std::fs::write(&path, "too short\n").unwrap();
    let repaired = load_or_create_token(&path).unwrap();
    assert_eq!(repaired.len(), 64);
    assert_ne!(repaired, replaced);
}

#[test]
fn the_first_line_is_ready_or_the_reason_of_the_cli() {
    let ready =
        r#"{"event":"ready","mode":"gateway","url":"http://127.0.0.1:51","version":"0.19.0"}"#;
    assert_eq!(
        first_line(ready),
        Ok(Running {
            url: "http://127.0.0.1:51".into(),
            version: "0.19.0".into(),
            mode: "gateway".into(),
        })
    );
    let refused = r#"{"schema_version":"3","ok":false,"error":{"code":"INVALID_ARGUMENT","message":"Cannot listen on 127.0.0.1:52"},"meta":{}}"#;
    assert_eq!(
        first_line(refused),
        Err(Failure::Refused("Cannot listen on 127.0.0.1:52".into()))
    );
    assert_eq!(
        first_line("plain text 53"),
        Err(Failure::Refused("plain text 53".into()))
    );
    assert_eq!(
        first_line(r#"{"event":"ready"}"#),
        Err(Failure::Refused(r#"{"event":"ready"}"#.into()))
    );
}

#[test]
fn the_log_keeps_the_latest_requests_and_a_few_other_lines() {
    let shared = Shared::default();
    for number in 0..MAX_REQUESTS + 3 {
        shared.record(&format!(
            r#"{{"unix_ms":{number},"request_id":"r","method":"GET","endpoint":"/v1/devices/{{id}}/info","device_id":"gate","status":502,"elapsed_ms":61,"reason":"device_unreachable"}}"#
        ));
    }
    shared.record(r#"{"unix_ms":900,"request_id":"r","method":"GET","endpoint":"/healthz","status":200,"elapsed_ms":0}"#);
    for number in 0..MAX_NOTICES + 2 {
        shared.record(&format!("WARNING {number}"));
    }
    shared.record("   ");
    let state = shared.state();
    assert_eq!(state.requests.len(), MAX_REQUESTS);
    assert_eq!(state.requests[0].unix_ms, 4);
    let last = &state.requests[MAX_REQUESTS - 1];
    assert_eq!(
        (
            last.endpoint.as_str(),
            last.status,
            &last.device_id,
            &last.reason
        ),
        ("/healthz", 200, &None, &None)
    );
    let previous = &state.requests[MAX_REQUESTS - 2];
    assert_eq!(previous.device_id.as_deref(), Some("gate"));
    assert_eq!(previous.reason.as_deref(), Some("device_unreachable"));
    assert_eq!(state.notices.len(), MAX_NOTICES);
    assert_eq!(state.notices[0], "WARNING 0");
}

#[test]
fn page_helpers_format_what_the_service_says() {
    let answer = r#"{"ok":true,"data":{"devices":[{"id":"gate","name":"Gate 61","target":"http://192.0.2.61/onvif/device_service","has_credentials":true,"tags":[]}]},"warnings":[],"meta":{}}"#;
    assert_eq!(
        served(answer),
        Ok(vec![Served {
            id: "gate".into(),
            name: "Gate 61".into(),
            target: "http://192.0.2.61/onvif/device_service".into(),
            has_credentials: true,
        }])
    );
    assert!(served(r#"{"ok":false,"error":{"code":"UNAUTHORIZED"}}"#).is_err());
    assert_eq!(
        example_request("http://127.0.0.1:62", Some("gate"), "<token>"),
        "curl -H \"Authorization: Bearer <token>\" http://127.0.0.1:62/v1/devices/gate/info"
    );
    assert_eq!(
        example_request("http://127.0.0.1:62", None, "t-63"),
        "curl -H \"Authorization: Bearer t-63\" http://127.0.0.1:62/v1/devices"
    );
    // 2026-12-23T01:02:03Z, eight hours east and five hours west of UTC.
    let unix_ms = 1_798_074_123_000;
    assert_eq!(clock(unix_ms, 0), "01:02:03");
    assert_eq!(clock(unix_ms, 8 * 3600), "09:02:03");
    assert_eq!(clock(unix_ms, -5 * 3600), "20:02:03");
}

/// The bundled CLI, for the tests that start it.
fn executable() -> PathBuf {
    PathBuf::from(std::env::var_os("OXDM_OXVIF_TEST").expect("OXDM_OXVIF_TEST"))
}

async fn until(controller: &Controller, done: impl Fn(&Phase) -> bool) -> Snapshot {
    for _ in 0..400 {
        let snapshot = controller.snapshot();
        if done(&snapshot.phase) {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("still {:?}", controller.snapshot().phase);
}

async fn get(url: &str, token: &str) -> (u16, serde_json::Value) {
    let response = reqwest::Client::new()
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (
        status,
        serde_json::from_str(&response.text().await.unwrap()).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the bundled CLI"]
async fn the_cameras_of_the_list_are_served_with_their_logins_until_stopped() {
    assert!(is_supported(&executable()).await);
    let mut state = oxvif::mock::DeviceState::default();
    state.users[0].password = "camera-secret-71".into();
    let user = state.users[0].username.clone();
    let camera = oxvif::mock::MockServer::builder()
        .initial_state(state)
        .enforce_auth(true)
        .start()
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let token_file = directory.path().join("token");
    let token = load_or_create_token(&token_file).unwrap();
    let mut with_login = device("Gate 72", camera.device_url());
    with_login.credentials = Some(Credentials {
        username: user,
        password: "camera-secret-71".into(),
    });
    let without = device("Yard 73", camera.device_url());
    let list = cameras(&[with_login, without], |device| {
        device.credentials.clone().unwrap_or_default()
    });

    let controller = Controller::default();
    let launch = || Launch {
        executable: executable(),
        token_file: token_file.clone(),
        port: 0,
        cameras: LaunchCameras::Supplied(cameras_document(&list)),
    };
    assert!(controller.start(launch()));
    // One service at a time.
    assert!(!controller.start(launch()));
    let snapshot = until(&controller, |phase| !matches!(phase, Phase::Starting)).await;
    let Phase::Running(running) = snapshot.phase else {
        panic!("{:?}", snapshot.phase);
    };
    assert_eq!(running.mode, "gateway");

    let (status, list) = get(&format!("{}/v1/devices", running.url), &token).await;
    assert_eq!(status, 200);
    let rows: Vec<_> = list["data"]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|device| (device["id"].clone(), device["has_credentials"].clone()))
        .collect();
    assert_eq!(
        rows,
        [
            ("gate-72".into(), true.into()),
            ("yard-73".into(), false.into())
        ]
    );
    let (status, info) = get(&format!("{}/v1/devices/gate-72/info", running.url), &token).await;
    assert_eq!((status, &info["ok"]), (200, &true.into()), "{info}");
    let (status, refused) = get(&format!("{}/v1/devices/yard-73/info", running.url), &token).await;
    assert_eq!(status, 502);
    assert_eq!(refused["error"]["reason"], "device_auth_rejected");
    let (status, _) = get(&format!("{}/v1/devices", running.url), "another-token-74").await;
    assert_eq!(status, 401);

    // The page shows these requests.
    let logged = until(&controller, |_| controller.snapshot().requests.len() >= 4).await;
    let endpoints: Vec<_> = logged
        .requests
        .iter()
        .map(|request| (request.endpoint.as_str(), request.status))
        .collect();
    assert_eq!(
        endpoints,
        [
            ("/v1/devices", 200),
            ("/v1/devices/{id}/info", 200),
            ("/v1/devices/{id}/info", 502),
            ("/v1/devices", 401),
        ]
    );
    assert_eq!(logged.requests[2].device_id.as_deref(), Some("yard-73"));

    let asked = std::time::Instant::now();
    controller.stop();
    assert_eq!(controller.snapshot().phase, Phase::Stopping);
    until(&controller, |phase| *phase == Phase::Stopped).await;
    // The service ended on request; ending it by force takes `STOP_TIMEOUT`.
    assert!(asked.elapsed() < STOP_TIMEOUT / 2, "{:?}", asked.elapsed());
    assert!(reqwest::Client::new()
        .get(format!("{}/healthz", running.url))
        .send()
        .await
        .is_err());
    // It can be started again.
    assert!(controller.start(launch()));
    until(&controller, |phase| matches!(phase, Phase::Running(_))).await;
    controller.stop();
    until(&controller, |phase| *phase == Phase::Stopped).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the bundled CLI"]
async fn a_service_that_cannot_start_says_why() {
    let directory = tempfile::tempdir().unwrap();
    let token_file = directory.path().join("token");
    load_or_create_token(&token_file).unwrap();
    let launch = |executable: PathBuf, cameras| Launch {
        executable,
        token_file: token_file.clone(),
        port: 0,
        cameras,
    };
    let manifest = directory.path().join("fleet.toml");
    std::fs::write(
        &manifest,
        "schema_version = 1\n[[devices]]\nid = \"Front\"\n",
    )
    .unwrap();

    let controller = Controller::default();
    assert!(controller.start(launch(executable(), LaunchCameras::Mock(manifest.clone()))));
    let failed = until(&controller, |phase| matches!(phase, Phase::Failed(_))).await;
    let Phase::Failed(Failure::Refused(reason)) = failed.phase else {
        panic!("{:?}", failed.phase);
    };
    assert!(reason.contains("invalid id `Front`"), "{reason}");

    // A failure does not block the next start.
    std::fs::write(
        &manifest,
        "schema_version = 1\n[[devices]]\nid = \"front\"\n",
    )
    .unwrap();
    assert!(controller.start(launch(executable(), LaunchCameras::Mock(manifest))));
    let running = until(&controller, |phase| !matches!(phase, Phase::Starting)).await;
    let Phase::Running(running) = running.phase else {
        panic!("{:?}", running.phase);
    };
    assert_eq!(running.mode, "mock");
    controller.stop();
    until(&controller, |phase| *phase == Phase::Stopped).await;

    let missing = directory.path().join("no-such-oxvif");
    assert!(controller.start(launch(missing, LaunchCameras::Registered)));
    let failed = until(&controller, |phase| matches!(phase, Phase::Failed(_))).await;
    assert!(
        matches!(failed.phase, Phase::Failed(Failure::Spawn(_))),
        "{:?}",
        failed.phase
    );
}
