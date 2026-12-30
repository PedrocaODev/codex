#![cfg(test)]

use super::AbsolutePathBuf;
use super::DaemonEligibility;
use super::LoaderOverrides;
use super::RemoteAppServerEndpoint;
use super::daemon_startup;
use super::resolve_explicit_remote_endpoint_for_startup;
use super::resolve_local_daemon_socket_for_connection;
use super::safe_to_log;
use pretty_assertions::assert_eq;
use std::sync::Mutex;
use tokio_tungstenite::tungstenite;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use tungstenite::client::IntoClientRequest;

#[test]
fn websocket_credentials_and_payloads_are_not_recorded_even_at_trace() {
    static RECORDED: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    for apply_filter in [false, true] {
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(|| RECORDED.make_writer()))
            .with(apply_filter.then(|| tracing_subscriber::filter::filter_fn(safe_to_log)));
        let _guard = subscriber.set_default();
        let mut request = "wss://example.test/".into_client_request().unwrap();
        request.headers_mut().insert(
            tungstenite::http::header::AUTHORIZATION,
            "Bearer private-fixture".parse().unwrap(),
        );
        let _wire =
            tungstenite::handshake::client::generate_request(request, /*extensions*/ None).unwrap();
        let mut socket = tungstenite::WebSocket::from_raw_socket(
            std::io::Cursor::new(b"\x81\x0bsdp:private".to_vec()),
            tungstenite::protocol::Role::Client,
            /*config*/ None,
        );
        assert_eq!(
            socket.read().unwrap().into_text().unwrap().as_str(),
            "sdp:private"
        );
        let mut socket = tungstenite::WebSocket::from_raw_socket(
            std::io::Cursor::new(b"\x88\x0f\x03\xe8private-close".to_vec()),
            tungstenite::protocol::Role::Client,
            /*config*/ None,
        );
        assert!(matches!(
            socket.read().unwrap(),
            tungstenite::Message::Close(_)
        ));
        tracing::debug!(target: "tungstenite::handshake::client", "handshake diagnostics");
        tracing::trace!(target: "codex_tui", "unrelated trace");
        let logs = String::from_utf8(std::mem::take(&mut *RECORDED.lock().unwrap())).unwrap();
        assert!(logs.contains("handshake diagnostics"));
        assert!(logs.contains("unrelated trace"));
        for secret in [
            "private-fixture",
            "sdp:private",
            "private-close",
            "7364703a70726976617465",
        ] {
            assert_eq!(logs.contains(secret), !apply_filter, "{secret}");
        }
    }
}

#[test]
fn embedded_override_classification_needs_no_wizard_auth() {
    let overrides = [("web_search".into(), toml::Value::String("live".into()))];
    let excluded = |kv: &[_]| {
        daemon_startup::config_exclusion(
            kv,
            &LoaderOverrides::default(),
            /*strict_config*/ false,
            /*bypass_hook_trust*/ false,
        )
        .is_some()
    };
    let mut eligibility = DaemonEligibility {
        excluded: excluded(&overrides),
        overrides_block_discovery: excluded(&overrides) && !excluded(&[]),
        overrides_may_block_auto_start: false,
        wizard_possible: false,
    };
    assert_eq!(eligibility.override_label("in_process"), "discovery_only");
    eligibility.overrides_may_block_auto_start = true;
    assert_eq!(eligibility.override_label("in_process"), "auto_start");
    eligibility.wizard_possible = true;
    assert!(!eligibility.needs_wizard_auth());
    assert_eq!(
        eligibility.override_label("in_process"),
        "auto_start_unknown"
    );
    assert_eq!(eligibility.override_label("unconfirmed"), "none");
}

#[cfg(unix)]
#[test]
fn resolve_explicit_and_implicit_endpoints_for_client_environment() -> std::io::Result<()> {
    use sha2::Digest;
    use sha2::Sha256;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    fn bind_verified(
        rendezvous: AbsolutePathBuf,
    ) -> std::io::Result<(
        std::os::unix::net::UnixListener,
        AbsolutePathBuf,
        AbsolutePathBuf,
    )> {
        let shared_dir = codex_uds::prepare_shared_daemon_socket_directory()?;
        let parent = rendezvous.as_path().parent().expect("parent");
        std::fs::create_dir_all(parent)?;
        let name = rendezvous.as_path().file_name().expect("filename");
        let canonical = std::fs::canonicalize(parent)?.join(name);
        let hash = Sha256::digest(canonical.as_os_str().as_bytes());
        let physical = shared_dir.join(format!("{hash:x}"));
        let _ = std::fs::remove_file(&physical);
        let _ = std::fs::remove_file(rendezvous.as_path());
        let listener = std::os::unix::net::UnixListener::bind(&physical)?;
        std::fs::set_permissions(&physical, std::fs::Permissions::from_mode(0o600))?;
        std::os::unix::fs::symlink(&physical, rendezvous.as_path())?;
        Ok((
            listener,
            rendezvous,
            AbsolutePathBuf::from_absolute_path(physical)?,
        ))
    }

    let temp_dir = tempfile::tempdir()?;
    let codex_home = temp_dir.path();
    let default_sock = codex_app_server_client::app_server_control_socket_path(codex_home)?;

    // 1. Missing default socket -> NotFound error.
    let err = resolve_explicit_remote_endpoint_for_startup(
        codex_home,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: default_sock.clone(),
        }),
    )
    .expect_err("missing default socket should return NotFound");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

    // 2. Unverified/SSH-forwarded default socket -> keeps default_sock, explicit_local = None.
    std::fs::create_dir_all(default_sock.as_path().parent().expect("parent"))?;
    let raw_default_listener = std::os::unix::net::UnixListener::bind(default_sock.as_path())?;
    let (ep, local) = resolve_explicit_remote_endpoint_for_startup(
        codex_home,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: default_sock.clone(),
        }),
    )?;
    assert_eq!(
        ep,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: default_sock.clone(),
        })
    );
    assert_eq!(local, None);
    assert_eq!(
        resolve_local_daemon_socket_for_connection(default_sock.clone()),
        default_sock
    );
    drop(raw_default_listener);
    let _ = std::fs::remove_file(default_sock.as_path());

    // 3. Verified default socket -> returns physical_path for both endpoint and explicit_local.
    let (_l_def, _r_def, physical_def) = bind_verified(default_sock.clone())?;
    let (ep, local) = resolve_explicit_remote_endpoint_for_startup(
        codex_home,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: default_sock.clone(),
        }),
    )?;
    assert_eq!(
        ep,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: physical_def.clone(),
        })
    );
    assert_eq!(local, Some(physical_def.clone()));
    assert_eq!(
        resolve_local_daemon_socket_for_connection(default_sock.clone()),
        physical_def
    );
    let _ = std::fs::remove_file(physical_def.as_path());
    let _ = std::fs::remove_file(default_sock.as_path());

    // 4. Verified custom socket -> returns physical_path for endpoint, explicit_local = None.
    let custom_sock = AbsolutePathBuf::from_absolute_path(codex_home.join("custom.sock"))?;
    let (_l_cust, _r_cust, physical_cust) = bind_verified(custom_sock.clone())?;
    let (ep, local) = resolve_explicit_remote_endpoint_for_startup(
        codex_home,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: custom_sock.clone(),
        }),
    )?;
    assert_eq!(
        ep,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: physical_cust.clone(),
        })
    );
    assert_eq!(local, None);
    let _ = std::fs::remove_file(physical_cust.as_path());
    let _ = std::fs::remove_file(custom_sock.as_path());

    // 5. Unverified custom socket -> keeps custom_sock, explicit_local = None.
    let raw_custom = AbsolutePathBuf::from_absolute_path(codex_home.join("raw-custom.sock"))?;
    let _raw_cust_listener = std::os::unix::net::UnixListener::bind(raw_custom.as_path())?;
    let (ep, local) = resolve_explicit_remote_endpoint_for_startup(
        codex_home,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: raw_custom.clone(),
        }),
    )?;
    assert_eq!(
        ep,
        Some(RemoteAppServerEndpoint::UnixSocket {
            socket_path: raw_custom,
        })
    );
    assert_eq!(local, None);

    // 6. WebSocket -> unchanged, explicit_local = None.
    let ws = RemoteAppServerEndpoint::WebSocket {
        websocket_url: "ws://127.0.0.1:4500/".to_string(),
        auth_token: None,
    };
    let (ep, local) = resolve_explicit_remote_endpoint_for_startup(codex_home, Some(ws.clone()))?;
    assert_eq!(ep, Some(ws));
    assert_eq!(local, None);

    Ok(())
}
