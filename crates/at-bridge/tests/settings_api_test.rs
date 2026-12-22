use std::sync::Arc;

use at_bridge::event_bus::EventBus;
use at_bridge::http_api::{api_router, ApiState};
use at_bridge::notifications::NotificationLevel;
use at_core::config::Config;
use at_core::settings::SettingsManager;
use serde_json::{json, Value};

/// Spin up an API server backed by a temp settings file on a random port.
async fn start_test_server() -> (String, Arc<ApiState>) {
    let event_bus = EventBus::new();
    let tmp_path = std::env::temp_dir()
        .join(format!("at-settings-api-test-{}", uuid::Uuid::new_v4()))
        .join("settings.toml");
    let settings_manager = Arc::new(SettingsManager::new(&tmp_path));

    let mut state = ApiState::new(event_bus).with_relaxed_rate_limits();
    // Replace the settings_manager with our temp one.
    state.settings_manager = settings_manager;
    let state = Arc::new(state);

    let router = api_router(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind to ephemeral port");
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    (format!("http://{addr}"), state)
}

// ===========================================================================
// GET /api/settings
// ===========================================================================

#[tokio::test]
async fn test_get_settings_returns_defaults() {
    let (base, _state) = start_test_server().await;

    let resp = reqwest::get(format!("{base}/api/settings")).await.unwrap();
    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["general"]["project_name"], "auto-tundra");
    assert_eq!(body["display"]["theme"], "dark");
    assert_eq!(body["display"]["font_size"], 14);
    assert_eq!(
        body["terminal"]["font_family"],
        "ui-monospace,\"SF Mono\",\"Menlo\",\"Consolas\",monospace"
    );
    assert_eq!(body["terminal"]["cursor_style"], "block");
    assert_eq!(body["security"]["sandbox_mode"], true);
}

#[tokio::test]
async fn test_get_settings_returns_saved_values() {
    let (base, state) = start_test_server().await;

    // Save custom settings to disk first
    let mut cfg = Config::default();
    cfg.display.theme = "ocean".into();
    cfg.terminal.font_size = 20;
    cfg.general.project_name = "saved-test".into();
    state.settings_manager.save(&cfg).unwrap();

    let resp = reqwest::get(format!("{base}/api/settings")).await.unwrap();
    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["general"]["project_name"], "saved-test");
    assert_eq!(body["display"]["theme"], "ocean");
    assert_eq!(body["terminal"]["font_size"], 20);
}

// ===========================================================================
// PUT /api/settings
// ===========================================================================

#[tokio::test]
async fn test_put_settings_full_replace() {
    let (base, _state) = start_test_server().await;
    let client = reqwest::Client::new();

    let mut cfg = Config::default();
    cfg.display.theme = "lime".into();
    cfg.terminal.font_family = "Fira Code".into();
    cfg.general.project_name = "put-test".into();

    let resp = client
        .put(format!("{base}/api/settings"))
        .json(&cfg)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Verify via GET
    let resp = reqwest::get(format!("{base}/api/settings")).await.unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["display"]["theme"], "lime");
    assert_eq!(body["terminal"]["font_family"], "Fira Code");
    assert_eq!(body["general"]["project_name"], "put-test");
}

#[tokio::test]
async fn test_put_settings_persists_to_disk() {
    let (base, state) = start_test_server().await;
    let client = reqwest::Client::new();

    let mut cfg = Config::default();
    cfg.display.theme = "forest".into();
    cfg.terminal.font_size = 22;

    let resp = client
        .put(format!("{base}/api/settings"))
        .json(&cfg)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Read directly from disk using the settings manager
    let disk_cfg = state.settings_manager.load().unwrap();
    assert_eq!(disk_cfg.display.theme, "forest");
    assert_eq!(disk_cfg.terminal.font_size, 22);
}

#[tokio::test]
async fn test_put_settings_validates_input() {
    let (base, _state) = start_test_server().await;
    let client = reqwest::Client::new();

    // Send invalid JSON body
    let resp = client
        .put(format!("{base}/api/settings"))
        .header("content-type", "application/json")
        .body("{invalid json}")
        .send()
        .await
        .unwrap();

    // Should return a 4xx error (422 for deserialization failure in axum)
    assert!(
        resp.status().is_client_error(),
        "Expected client error, got {}",
        resp.status()
    );
}

// ===========================================================================
// PATCH /api/settings
// ===========================================================================

#[tokio::test]
async fn test_patch_settings_deep_merge() {
    let (base, _state) = start_test_server().await;
    let client = reqwest::Client::new();

    // First set some initial values via PUT
    let mut cfg = Config::default();
    cfg.display.theme = "dark".into();
    cfg.display.font_size = 14;
    cfg.terminal.font_family = "ui-monospace,\"SF Mono\",\"Menlo\",\"Consolas\",monospace".into();
    cfg.terminal.font_size = 14;

    client
        .put(format!("{base}/api/settings"))
        .json(&cfg)
        .send()
        .await
        .unwrap();

    // Patch only display.theme — terminal should be preserved
    let patch = json!({
        "display": {
            "theme": "neo"
        }
    });

    let resp = client
        .patch(format!("{base}/api/settings"))
        .json(&patch)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["display"]["theme"], "neo");
    // Terminal should still have its original values
    assert_eq!(
        body["terminal"]["font_family"],
        "ui-monospace,\"SF Mono\",\"Menlo\",\"Consolas\",monospace"
    );
    assert_eq!(body["terminal"]["font_size"], 14);
}

#[tokio::test]
async fn test_patch_settings_partial_update() {
    let (base, _state) = start_test_server().await;
    let client = reqwest::Client::new();

    let patch = json!({
        "terminal": {
            "font_size": 18
        }
    });

    let resp = client
        .patch(format!("{base}/api/settings"))
        .json(&patch)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["terminal"]["font_size"], 18);
    // Other terminal fields should still be defaults
    assert_eq!(
        body["terminal"]["font_family"],
        "ui-monospace,\"SF Mono\",\"Menlo\",\"Consolas\",monospace"
    );
    assert_eq!(body["terminal"]["cursor_style"], "block");
}

#[tokio::test]
async fn test_patch_settings_preserves_unmodified_fields() {
    let (base, state) = start_test_server().await;
    let client = reqwest::Client::new();

    // Set initial values
    let mut cfg = Config::default();
    cfg.integrations.github_token_env = "CUSTOM_GH_TOKEN".into();
    cfg.integrations.github_owner = Some("test-org".into());
    cfg.display.theme = "dusk".into();
    cfg.terminal.font_size = 16;
    state.settings_manager.save(&cfg).unwrap();

    // Patch only display theme
    let patch = json!({
        "display": {
            "theme": "retro"
        }
    });

    let resp = client
        .patch(format!("{base}/api/settings"))
        .json(&patch)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["display"]["theme"], "retro");
    // These should be preserved
    assert_eq!(body["integrations"]["github_token_env"], "CUSTOM_GH_TOKEN");
    assert_eq!(body["integrations"]["github_owner"], "test-org");
    assert_eq!(body["terminal"]["font_size"], 16);
}

/// Write an invalid settings file (type error) and return its contents.
fn write_invalid_settings(state: &ApiState) -> String {
    let path = state.settings_manager.path().clone();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text = "[general]\nproject_name = \"my-project\"\n\n[display]\nfont_size = \"14\"\n";
    std::fs::write(&path, text).unwrap();
    text.to_string()
}

#[tokio::test]
async fn test_patch_settings_refuses_to_overwrite_invalid_file() {
    let (base, state) = start_test_server().await;
    let original = write_invalid_settings(&state);

    let resp = reqwest::Client::new()
        .patch(format!("{base}/api/settings"))
        .json(&json!({"display": {"compact_mode": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    let body: Value = resp.json().await.unwrap();
    assert!(body["error"].as_str().unwrap().contains("invalid"));

    // The user's file must be left exactly as it was, not replaced by defaults.
    let on_disk = std::fs::read_to_string(state.settings_manager.path()).unwrap();
    assert_eq!(on_disk, original);
}

#[tokio::test]
async fn test_direct_mode_refuses_to_overwrite_invalid_file() {
    let (base, state) = start_test_server().await;
    let original = write_invalid_settings(&state);

    let resp = reqwest::Client::new()
        .post(format!("{base}/api/settings/direct-mode"))
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    let on_disk = std::fs::read_to_string(state.settings_manager.path()).unwrap();
    assert_eq!(on_disk, original);
}

#[tokio::test]
async fn test_get_settings_reports_invalid_file() {
    let (base, state) = start_test_server().await;
    write_invalid_settings(&state);

    let resp = reqwest::get(format!("{base}/api/settings")).await.unwrap();
    assert_eq!(resp.status(), 409);
    let body: Value = resp.json().await.unwrap();
    assert!(body["path"].as_str().unwrap().ends_with("settings.toml"));
}

#[tokio::test]
async fn test_patch_settings_roundtrip_keeps_unrelated_sections() {
    let (base, state) = start_test_server().await;
    let mut cfg = Config::default();
    cfg.providers.local_base_url = "http://gpu:8000".into();
    cfg.security.allowed_origins = vec!["https://ui.example".into()];
    cfg.agents.direct_mode = true;
    state.settings_manager.save(&cfg).unwrap();

    let resp = reqwest::Client::new()
        .patch(format!("{base}/api/settings"))
        .json(&json!({"display": {"theme": "light"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let disk = state.settings_manager.load().unwrap();
    assert_eq!(disk.display.theme, "light");
    assert_eq!(disk.providers.local_base_url, "http://gpu:8000");
    assert_eq!(
        disk.security.allowed_origins,
        vec!["https://ui.example".to_string()]
    );
    assert!(disk.agents.direct_mode);
}

// ===========================================================================
// Notification Settings API
// ===========================================================================

#[tokio::test]
async fn test_get_notification_settings() {
    let (base, _state) = start_test_server().await;

    // Notification count endpoint returns defaults (0 unread, 0 total)
    let resp = reqwest::get(format!("{base}/api/notifications/count"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["unread"], 0);
    assert_eq!(body["total"], 0);
}

#[tokio::test]
async fn test_update_notification_settings() {
    let (base, state) = start_test_server().await;

    // Add a notification and verify it shows up
    {
        let mut store = state.notification_store.write().await;
        store.add(
            "Task Complete",
            "Build finished",
            NotificationLevel::Success,
            "system",
        );
        store.add(
            "Task Failed",
            "Tests failed",
            NotificationLevel::Error,
            "system",
        );
    }

    let resp = reqwest::get(format!("{base}/api/notifications/count"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["unread"], 2);
    assert_eq!(body["total"], 2);

    // List all notifications
    let resp = reqwest::get(format!("{base}/api/notifications"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let body: Vec<Value> = resp.json().await.unwrap();
    assert_eq!(body.len(), 2);

    // Verify notification fields
    let titles: Vec<&str> = body.iter().map(|n| n["title"].as_str().unwrap()).collect();
    assert!(titles.contains(&"Task Complete"));
    assert!(titles.contains(&"Task Failed"));
}

// These new controls retain/join their server task; they exercise the actual router.
struct EditTestServer {
    base: String,
    state: Arc<ApiState>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for EditTestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl EditTestServer {
    async fn start() -> Self {
        let path = std::env::temp_dir()
            .join(format!("at-settings-edit-http-{}", uuid::Uuid::new_v4()))
            .join("settings.toml");
        let mut state = ApiState::new(EventBus::new()).with_relaxed_rate_limits();
        state.settings_manager = Arc::new(SettingsManager::new(path));
        let state = Arc::new(state);
        let router = api_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { base, state, task }
    }
    async fn finish(mut self) {
        self.task.abort();
        let result = (&mut self.task).await;
        assert!(result.is_ok() || result.unwrap_err().is_cancelled());
        if self
            .state
            .settings_manager
            .path()
            .parent()
            .unwrap()
            .exists()
        {
            std::fs::remove_dir_all(self.state.settings_manager.path().parent().unwrap()).unwrap();
        }
    }
}

#[tokio::test]
async fn editor_http_patch_preserves_profiles_and_put_still_resets() {
    let server = EditTestServer::start().await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("{}/api/settings", server.base);
    let mut config = Config::default();
    config
        .api_profiles
        .profiles
        .push(at_core::config::ApiProfileEntry {
            name: "custom".into(),
            base_url: "https://example.invalid".into(),
            api_key_env: "CUSTOM_KEY".into(),
        });
    config.general.project_name = "keep-project".into();
    config.integrations.github_owner = Some("clear-me".into());
    config.terminal.font_size = 23;
    server.state.settings_manager.save(&config).unwrap();
    let response = client
        .patch(&url)
        .json(
            &json!({"notifications":{"sound_enabled":false}, "integrations":{"github_owner":null}}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["api_profiles"]["profiles"][0]["name"], "custom");
    assert_eq!(body["general"]["project_name"], "keep-project");
    assert_eq!(body["terminal"]["font_size"], 23);
    assert!(body["integrations"]["github_owner"].is_null());
    assert_eq!(
        server
            .state
            .settings_manager
            .load()
            .unwrap()
            .api_profiles
            .profiles[0]
            .base_url,
        "https://example.invalid"
    );
    // Deliberately clearing an array remains supported by PATCH.
    let removed = client
        .patch(&url)
        .json(&json!({"api_profiles":{"profiles":[]}}))
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 200);
    assert!(server
        .state
        .settings_manager
        .load()
        .unwrap()
        .api_profiles
        .profiles
        .is_empty());
    server.state.settings_manager.save(&config).unwrap();
    let reset = client
        .put(&url)
        .json(&Config::default())
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 200);
    let reset_disk = server.state.settings_manager.load().unwrap();
    assert!(reset_disk.api_profiles.profiles.is_empty());
    assert_eq!(
        reset_disk.general.project_name,
        Config::default().general.project_name
    );
    server.finish().await;
}

#[tokio::test]
async fn editor_http_get_and_patch_refuse_bad_stored_state() {
    let server = EditTestServer::start().await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("{}/api/settings", server.base);
    let path = server.state.settings_manager.path();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
    assert!(!path.exists());
    assert_eq!(
        client
            .patch(&url)
            .json(&json!({"display":{"font_size":18}}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        server
            .state
            .settings_manager
            .load()
            .unwrap()
            .display
            .font_size,
        18
    );
    for text in ["not valid = [", "[kanban]\ncolumn_mode = \"\"\n"] {
        std::fs::write(path, text).unwrap();
        let get = client.get(&url).send().await.unwrap();
        assert_eq!(get.status(), 409);
        assert!(get.json::<Value>().await.unwrap()["error"].is_string());
        let patch = client
            .patch(&url)
            .json(&json!({"display":{"font_size":20}}))
            .send()
            .await
            .unwrap();
        assert_eq!(patch.status(), 409);
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }
    std::fs::remove_file(path).unwrap();
    std::fs::create_dir(path).unwrap();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 500);
    assert_eq!(
        client
            .patch(&url)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        500
    );
    assert!(path.is_dir());
    server.finish().await;
}

#[tokio::test]
async fn profile_create_http_patch_persists_append_without_replacing_other_settings() {
    let server = EditTestServer::start().await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("{}/api/settings", server.base);
    let mut config = Config::default();
    config
        .api_profiles
        .profiles
        .push(at_core::config::ApiProfileEntry {
            name: "existing".into(),
            base_url: "https://old.invalid".into(),
            api_key_env: "OLD_KEY".into(),
        });
    config.general.project_name = "unchanged".into();
    config.display.font_size = 21;
    server.state.settings_manager.save(&config).unwrap();
    let loaded: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
    let mut profiles = loaded["api_profiles"]["profiles"]
        .as_array()
        .unwrap()
        .clone();
    profiles.push(json!({"name":"new","base_url":"https://new.invalid","api_key_env":"NEW_KEY"}));
    let partial = json!({"api_profiles":{"profiles":profiles}});
    let response = client.patch(&url).json(&partial).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["api_profiles"]["profiles"],
        partial["api_profiles"]["profiles"]
    );
    let disk = server.state.settings_manager.load().unwrap();
    assert_eq!(disk.api_profiles.profiles.len(), 2);
    assert_eq!(disk.api_profiles.profiles[0].api_key_env, "OLD_KEY");
    assert_eq!(disk.api_profiles.profiles[1].api_key_env, "NEW_KEY");
    assert_eq!(disk.general.project_name, "unchanged");
    assert_eq!(disk.display.font_size, 21);
    assert_eq!(
        client
            .patch(&url)
            .json(&json!({"display":{"font_size":23}}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let reloaded: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
    assert_eq!(
        reloaded["api_profiles"]["profiles"],
        partial["api_profiles"]["profiles"]
    );
    let before = std::fs::read(server.state.settings_manager.path()).unwrap();
    let invalid = client
        .patch(&url)
        .json(&json!({"api_profiles":{"profiles":"invalid"}}))
        .send()
        .await
        .unwrap();
    assert!(invalid.status().is_client_error());
    assert_eq!(
        std::fs::read(server.state.settings_manager.path()).unwrap(),
        before
    );
    server.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_http_edits_preserve_every_acknowledged_field() {
    let (base, state) = start_test_server().await;
    let client = reqwest::Client::new();
    let url = format!("{base}/api/settings");
    for round in 0..8 {
        let project = format!("concurrent-project-{round}");
        let theme = format!("concurrent-theme-{round}");
        let project_request = client
            .patch(&url)
            .json(&json!({"general": {"project_name": project}}))
            .send();
        let theme_request = client
            .patch(&url)
            .json(&json!({"display": {"theme": theme}}))
            .send();
        let (project_response, theme_response) = tokio::join!(project_request, theme_request);
        assert_eq!(project_response.unwrap().status(), 200);
        assert_eq!(theme_response.unwrap().status(), 200);
        let reopened = SettingsManager::new(state.settings_manager.path())
            .load()
            .unwrap();
        assert_eq!(reopened.general.project_name, project);
        assert_eq!(reopened.display.theme, theme);

        let enabled = round % 2 == 0;
        let font = 18 + round % 2;
        let patch_request = client
            .patch(&url)
            .json(&json!({"terminal": {"font_size": font}}))
            .send();
        let direct_mode_request = client
            .post(format!("{base}/api/settings/direct-mode"))
            .json(&json!({"enabled": enabled}))
            .send();
        let (patch_response, direct_mode_response) =
            tokio::join!(patch_request, direct_mode_request);
        assert_eq!(patch_response.unwrap().status(), 200);
        assert_eq!(direct_mode_response.unwrap().status(), 200);
        let reopened = SettingsManager::new(state.settings_manager.path())
            .load()
            .unwrap();
        assert_eq!(reopened.general.project_name, project);
        assert_eq!(reopened.display.theme, theme);
        assert_eq!(reopened.terminal.font_size, font);
        assert_eq!(reopened.agents.direct_mode, enabled);
    }
    std::fs::remove_dir_all(state.settings_manager.path().parent().unwrap()).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn settings_http_reports_busy_without_acknowledging_a_lost_edit() {
    let (base, state) = start_test_server().await;
    state.settings_manager.save(&Config::default()).unwrap();
    let path = state.settings_manager.path();
    let before = std::fs::read(path).unwrap();
    let sidecar = path.parent().unwrap().join(".settings.toml.lock");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(sidecar)
        .unwrap();
    held.lock().unwrap();
    let client = reqwest::Client::new();
    let request = client
        .patch(format!("{base}/api/settings"))
        .json(&json!({"general": {"project_name": "after-busy"}}))
        .send();
    let started = std::time::Instant::now();
    let heartbeat = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "settings contention blocked the current-thread async executor"
        );
    };
    let (response, ()) = tokio::join!(request, heartbeat);
    assert_eq!(response.unwrap().status(), 503);
    assert_eq!(std::fs::read(path).unwrap(), before);
    drop(held);
    let response = client
        .patch(format!("{base}/api/settings"))
        .json(&json!({"general": {"project_name": "after-busy"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        SettingsManager::new(path)
            .load()
            .unwrap()
            .general
            .project_name,
        "after-busy"
    );
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
