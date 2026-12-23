#![allow(non_snake_case)]
//! The page that starts and stops the oxvif HTTP service.

use dioxus::prelude::*;
use serde::Deserialize;

use super::{
    cameras, cameras_document, is_supported, load_or_create_token, replace_token, token_path,
    Failure, HttpServiceState, Launch, LaunchCameras, Phase, Request, Source, MAX_CAMERAS,
};
use crate::{
    components::Icon,
    console::ConsoleState,
    i18n,
    state::{ConfirmDialog, Ctx, Locale, ToastLevel},
    util::copy_to_clipboard,
};

/// Requests shown; the controller keeps more.
const SHOWN_REQUESTS: usize = 50;

/// One camera as the running service lists it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(super) struct Served {
    pub id: String,
    pub name: String,
    pub target: String,
    pub has_credentials: bool,
}

#[derive(Deserialize)]
struct ServedAnswer {
    data: ServedData,
}

#[derive(Deserialize)]
struct ServedData {
    devices: Vec<Served>,
}

pub(super) fn served(answer: &str) -> Result<Vec<Served>, String> {
    serde_json::from_str::<ServedAnswer>(answer)
        .map(|answer| answer.data.devices)
        .map_err(|error| error.to_string())
}

/// Ask the running service which cameras it offers.
async fn served_devices(url: &str, token: &str) -> Result<Vec<Served>, String> {
    let answer = reqwest::Client::new()
        .get(format!("{url}/v1/devices"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .text()
        .await
        .map_err(|error| error.to_string())?;
    served(&answer)
}

/// The request a user can try first. `token` is what the caller wants shown.
pub(super) fn example_request(url: &str, device: Option<&str>, token: &str) -> String {
    let path = device.map_or_else(
        || "/v1/devices".to_owned(),
        |id| format!("/v1/devices/{id}/info"),
    );
    format!("curl -H \"Authorization: Bearer {token}\" {url}{path}")
}

/// Wall-clock time of a request, `offset_seconds` east of UTC.
pub(super) fn clock(unix_ms: u64, offset_seconds: i64) -> String {
    let seconds = i64::try_from(unix_ms / 1000).unwrap_or(0) + offset_seconds;
    let day = seconds.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", day / 3600, day / 60 % 60, day % 60)
}

fn failure_text(locale: Locale, failure: &Failure) -> String {
    match failure {
        Failure::Spawn(cause) => format!("{} {cause}", i18n::t(locale, "http_fail_spawn")),
        Failure::Refused(cause) => format!("{} {cause}", i18n::t(locale, "http_fail_refused")),
        Failure::NotReady => i18n::t(locale, "http_fail_not_ready").to_owned(),
        Failure::Ended(Some(code)) => format!("{} ({code})", i18n::t(locale, "http_fail_ended")),
        Failure::Ended(None) => i18n::t(locale, "http_fail_ended").to_owned(),
    }
}

fn copy(ctx: Ctx, text: &str, copied: &'static str) {
    match copy_to_clipboard(text) {
        Ok(()) => ctx.push_toast(ToastLevel::Success, i18n::t(*ctx.locale.peek(), copied)),
        Err(error) => ctx.push_toast(ToastLevel::Error, error),
    }
}

#[component]
pub fn HttpServiceView() -> Element {
    let ctx = use_context::<Ctx>();
    let state = use_context::<HttpServiceState>();
    let console = use_context::<ConsoleState>();
    let locale = *ctx.locale.read();
    let snapshot = state.snapshot.read().clone();
    let active = snapshot.phase.is_active();
    let source = *state.source.read();
    let mut source_signal = state.source;
    let mut port_signal = state.port;
    let mut manifest_signal = state.manifest;

    let mut token = use_signal(|| token_path().and_then(|path| load_or_create_token(&path).ok()));
    let mut token_shown = use_signal(|| false);
    // `None` without a CLI, else whether it can be started as a service.
    let supported = use_resource(move || {
        let executable = console.executable();
        async move {
            match executable {
                Some(executable) => Some(is_supported(&executable).await),
                None => None,
            }
        }
    });
    let running_url = use_memo(move || match &state.snapshot.read().phase {
        Phase::Running(running) => Some(running.url.clone()),
        _ => None,
    });
    let served = use_resource(move || {
        let url = running_url.read().clone();
        let token = token.read().clone();
        async move {
            match (url, token) {
                (Some(url), Some(token)) => Some(served_devices(&url, &token).await),
                _ => None,
            }
        }
    });

    let start = move |_| {
        let fail = |key: &'static str| ctx.push_toast(ToastLevel::Error, i18n::t(locale, key));
        let Some(executable) = console.executable() else {
            return fail("http_err_no_cli");
        };
        let (Some(token_file), true) = (token_path(), token.peek().is_some()) else {
            return fail("http_err_token");
        };
        let Ok(port) = state.port.peek().trim().parse::<u16>() else {
            return fail("http_err_port");
        };
        let launch_cameras = match *state.source.peek() {
            Source::DeviceList => {
                let devices = ctx.devices.peek();
                if devices.is_empty() {
                    return fail("http_err_no_devices");
                }
                if devices.len() > MAX_CAMERAS {
                    return fail("http_err_too_many");
                }
                let list = cameras(&devices, |device| ctx.credentials_for(device));
                LaunchCameras::Supplied(cameras_document(&list))
            }
            Source::CliRegistry => LaunchCameras::Registered,
            Source::Mock => match state.manifest.peek().clone() {
                Some(manifest) => LaunchCameras::Mock(manifest),
                None => return fail("http_err_no_manifest"),
            },
        };
        state.controller().start(Launch {
            executable,
            token_file,
            port,
            cameras: launch_cameras,
        });
    };

    let (dot, status) = match &snapshot.phase {
        Phase::Stopped => ("status-dot status-dot--unknown", "http_status_stopped"),
        Phase::Starting => ("status-dot status-dot--manual", "http_status_starting"),
        Phase::Running(_) => ("status-dot status-dot--online", "http_status_running"),
        Phase::Stopping => ("status-dot status-dot--manual", "http_status_stopping"),
        Phase::Failed(_) => ("status-dot status-dot--offline", "http_status_failed"),
    };
    let device_count = ctx.devices.read().len();
    let manifest_text = match &*manifest_signal.read() {
        Some(path) => path.display().to_string(),
        None => i18n::t(locale, "http_manifest_none").to_owned(),
    };
    let token_icon = if *token_shown.read() {
        "eye-off"
    } else {
        "eye"
    };
    let token_text = match (&*token.read(), *token_shown.read()) {
        (Some(token), true) => token.clone(),
        (Some(_), false) => "\u{2022}".repeat(16),
        (None, _) => i18n::t(locale, "http_err_token").to_owned(),
    };
    let cli_problem = match &*supported.read_unchecked() {
        Some(None) => Some("http_err_no_cli"),
        Some(Some(false)) => Some("http_err_cli_old"),
        _ => None,
    };
    let sources = [
        (
            Source::DeviceList,
            "http_source_devices",
            "http_source_devices_hint",
        ),
        (
            Source::CliRegistry,
            "http_source_cli",
            "http_source_cli_hint",
        ),
        (Source::Mock, "http_source_mock", "http_source_mock_hint"),
    ];

    rsx! {
        div { class: "http-view",
            div { class: "content-header",
                Icon { name: "server", size: 20 }
                span { class: "content-title", {i18n::t(locale, "http_title")} }
            }
            div { class: "http-body",
                p { class: "http-intro", {i18n::t(locale, "http_intro")} }
                if let Some(problem) = cli_problem {
                    div { class: "http-problem", {i18n::t(locale, problem)} }
                }

                div { class: "http-status",
                    span { class: dot }
                    span { class: "http-status-text", {i18n::t(locale, status)} }
                    if let Phase::Running(running) = &snapshot.phase {
                        code { class: "http-url", "{running.url}" }
                        button {
                            class: "btn btn-sm btn-ghost",
                            onclick: {
                                let url = running.url.clone();
                                move |_| copy(ctx, &url, "http_url_copied")
                            },
                            Icon { name: "clipboard-copy", size: 12 }
                            {i18n::t(locale, "http_url_copy")}
                        }
                        span { class: "http-version", "oxvif {running.version}" }
                    }
                    div { class: "http-status-actions",
                        if active {
                            button {
                                class: "btn btn-md btn-danger",
                                disabled: matches!(snapshot.phase, Phase::Stopping),
                                onclick: move |_| state.controller().stop(),
                                {i18n::t(locale, "http_stop")}
                            }
                        } else {
                            button {
                                class: "btn btn-md btn-primary",
                                disabled: cli_problem.is_some(),
                                onclick: start,
                                {i18n::t(locale, "http_start")}
                            }
                        }
                    }
                }
                if let Phase::Failed(failure) = &snapshot.phase {
                    div { class: "http-problem", {failure_text(locale, failure)} }
                }
                for notice in snapshot.notices.iter() {
                    div { class: "http-notice", "{notice}" }
                }

                div { class: "http-section",
                    h3 { {i18n::t(locale, "http_source")} }
                    for (choice, label, hint) in sources {
                        label { class: "http-source",
                            input {
                                r#type: "radio",
                                name: "http-source",
                                checked: source == choice,
                                disabled: active,
                                onchange: move |_| source_signal.set(choice),
                            }
                            div {
                                div { class: "http-source-name",
                                    {i18n::t(locale, label)}
                                    if choice == Source::DeviceList {
                                        span { class: "http-count", "{device_count}" }
                                    }
                                }
                                div { class: "form-hint", {i18n::t(locale, hint)} }
                            }
                        }
                    }
                    if source == Source::Mock {
                        div { class: "form-input-row http-manifest",
                            button {
                                class: "btn btn-sm btn-ghost",
                                disabled: active,
                                onclick: move |_| {
                                    spawn(async move {
                                        let dialog = rfd::AsyncFileDialog::new()
                                            .add_filter("TOML", &["toml"]);
                                        if let Some(file) = dialog.pick_file().await {
                                            manifest_signal.set(Some(file.path().to_owned()));
                                        }
                                    });
                                },
                                {i18n::t(locale, "http_manifest_choose")}
                            }
                            span { class: "http-manifest-path", "{manifest_text}" }
                        }
                    }
                    div { class: "form-hint", {i18n::t(locale, "http_restart_hint")} }
                }

                div { class: "http-section http-settings",
                    div { class: "form-field",
                        label { class: "form-label", r#for: "http-port", {i18n::t(locale, "http_port")} }
                        input {
                            id: "http-port",
                            class: "form-input http-port",
                            inputmode: "numeric",
                            disabled: active,
                            value: "{port_signal}",
                            oninput: move |event| port_signal.set(event.value()),
                        }
                        div { class: "form-hint", {i18n::t(locale, "http_port_hint")} }
                    }
                    div { class: "form-field",
                        span { class: "form-label", {i18n::t(locale, "http_token")} }
                        div { class: "form-input-row",
                            code { class: "http-token", "{token_text}" }
                            button {
                                class: "btn btn-sm btn-ghost",
                                onclick: move |_| {
                                    let shown = *token_shown.peek();
                                    token_shown.set(!shown);
                                },
                                Icon { name: token_icon, size: 12 }
                            }
                            button {
                                class: "btn btn-sm btn-ghost",
                                disabled: token.read().is_none(),
                                onclick: move |_| {
                                    if let Some(token) = &*token.peek() {
                                        copy(ctx, token, "http_token_copied");
                                    }
                                },
                                Icon { name: "clipboard-copy", size: 12 }
                                {i18n::t(locale, "http_token_copy")}
                            }
                            button {
                                class: "btn btn-sm btn-ghost",
                                disabled: active,
                                onclick: move |_| {
                                    ctx.dialog.clone().set(Some(ConfirmDialog {
                                        title: i18n::t(locale, "http_token_replace").to_string(),
                                        message: i18n::t(locale, "http_token_replace_confirm").to_string(),
                                        confirm_label: i18n::t(locale, "btn_confirm").to_string(),
                                        cancel_label: i18n::t(locale, "btn_cancel").to_string(),
                                        dangerous: true,
                                        on_confirm: EventHandler::new(move |()| {
                                            match token_path().map(|path| replace_token(&path)) {
                                                Some(Ok(new)) => {
                                                    token.set(Some(new));
                                                    ctx.push_toast(
                                                        ToastLevel::Success,
                                                        i18n::t(locale, "http_token_replaced"),
                                                    );
                                                }
                                                _ => ctx.push_toast(
                                                    ToastLevel::Error,
                                                    i18n::t(locale, "http_err_token"),
                                                ),
                                            }
                                        }),
                                    }));
                                },
                                Icon { name: "refresh-cw", size: 12 }
                                {i18n::t(locale, "http_token_replace")}
                            }
                        }
                        div { class: "form-hint", {i18n::t(locale, "http_token_hint")} }
                    }
                }

                if let Phase::Running(running) = &snapshot.phase {
                    ServedCameras {
                        url: running.url.clone(),
                        token: token.read().clone().unwrap_or_default(),
                        served: served.read_unchecked().clone().flatten(),
                    }
                }

                div { class: "http-section",
                    h3 { {i18n::t(locale, "http_requests")} }
                    if snapshot.requests.is_empty() {
                        div { class: "tab-empty", {i18n::t(locale, "http_requests_empty")} }
                    } else {
                        RequestTable { requests: snapshot.requests.iter().rev().take(SHOWN_REQUESTS).cloned().collect::<Vec<_>>() }
                    }
                }
            }
        }
    }
}

#[component]
fn ServedCameras(
    url: String,
    token: String,
    served: Option<Result<Vec<Served>, String>>,
) -> Element {
    let ctx = use_context::<Ctx>();
    let locale = *ctx.locale.read();
    let first = match &served {
        Some(Ok(devices)) => devices.first().map(|device| device.id.clone()),
        _ => None,
    };
    let shown = example_request(&url, first.as_deref(), "<token>");
    let with_token = example_request(&url, first.as_deref(), &token);

    rsx! {
        div { class: "http-section",
            h3 { {i18n::t(locale, "http_served")} }
            match &served {
                None => rsx! { div { class: "tab-loading", {i18n::t(locale, "loading")} } },
                Some(Err(error)) => rsx! { div { class: "http-problem", "{error}" } },
                Some(Ok(devices)) if devices.is_empty() => rsx! {
                    div { class: "tab-empty", {i18n::t(locale, "http_served_empty")} }
                },
                Some(Ok(devices)) => rsx! {
                    table { class: "prop-table http-table",
                        thead {
                            tr { class: "prop-table-header",
                                th { {i18n::t(locale, "http_served_id")} }
                                th { {i18n::t(locale, "http_served_name")} }
                                th { {i18n::t(locale, "http_served_address")} }
                                th { {i18n::t(locale, "http_served_login")} }
                                th {}
                            }
                        }
                        tbody {
                            for device in devices.iter() {
                                tr { key: "{device.id}",
                                    td { code { "{device.id}" } }
                                    td { "{device.name}" }
                                    td { "{device.target}" }
                                    td {
                                        {i18n::t(locale, if device.has_credentials { "http_served_has_login" } else { "http_served_no_login" })}
                                    }
                                    td {
                                        button {
                                            class: "btn btn-sm btn-ghost",
                                            onclick: {
                                                let target = device.target.clone();
                                                move |_| {
                                                    if let Err(error) = crate::util::open_web_page(&target) {
                                                        ctx.push_toast(ToastLevel::Error, error);
                                                    }
                                                }
                                            },
                                            Icon { name: "globe", size: 12 }
                                            {i18n::t(locale, "http_served_open")}
                                        }
                                    }
                                }
                            }
                        }
                    }
                },
            }
            div { class: "http-example",
                span { class: "form-label", {i18n::t(locale, "http_example")} }
                div { class: "form-input-row",
                    code { class: "http-example-text", "{shown}" }
                    button {
                        class: "btn btn-sm btn-ghost",
                        onclick: move |_| copy(ctx, &with_token, "http_example_copied"),
                        Icon { name: "clipboard-copy", size: 12 }
                        {i18n::t(locale, "http_example_copy")}
                    }
                }
                div { class: "form-hint", {i18n::t(locale, "http_docs_hint")} }
            }
        }
    }
}

#[component]
fn RequestTable(requests: Vec<Request>) -> Element {
    let ctx = use_context::<Ctx>();
    let locale = *ctx.locale.read();
    let offset = time::UtcOffset::current_local_offset()
        .map_or(0, |offset| i64::from(offset.whole_seconds()));

    rsx! {
        table { class: "prop-table http-table",
            thead {
                tr { class: "prop-table-header",
                    th { {i18n::t(locale, "http_col_time")} }
                    th { {i18n::t(locale, "http_col_request")} }
                    th { {i18n::t(locale, "http_col_camera")} }
                    th { {i18n::t(locale, "http_col_status")} }
                    th { {i18n::t(locale, "http_col_duration")} }
                }
            }
            tbody {
                for request in requests.iter() {
                    tr {
                        td { {clock(request.unix_ms, offset)} }
                        td { code { "{request.method} {request.endpoint}" } }
                        td { {request.device_id.clone().unwrap_or_default()} }
                        td { class: if request.status < 400 { "http-ok" } else { "http-failed" },
                            "{request.status}"
                            if let Some(reason) = &request.reason {
                                " {reason}"
                            }
                        }
                        td { "{request.elapsed_ms} ms" }
                    }
                }
            }
        }
    }
}
