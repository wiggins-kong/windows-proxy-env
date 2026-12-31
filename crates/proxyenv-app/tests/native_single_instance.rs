//! Tests for `SingleInstanceScope` (pure named kernel events; zero registry or file I/O).
//! Production event name is only checked via `event_name_for` (never created/signaled) so a real
//! running production instance can never be affected.

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proxyenv_app::native::NativeEvent;
use proxyenv_app::single_instance::SingleInstanceScope;
use proxyenv_core::AppRuntimeOptions;

fn isolated_runtime(tag: &str) -> AppRuntimeOptions {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let id = format!("t4-{tag}-{}-{nanos}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    AppRuntimeOptions {
        data_dir: std::env::temp_dir()
            .join("ProxyEnv2.IsolatedTests")
            .join(&id),
        env_sub_key: format!("Software\\ProxyEnv2.IsolatedTests\\{id}\\Environment"),
        is_isolated: true,
        configuration_error: None,
    }
}

#[test]
fn event_name_matches_contract_vectors() {
    let vec_runtime = AppRuntimeOptions {
        data_dir: PathBuf::from(r"C:\Temp\ProxyEnvVec"),
        env_sub_key: r"Software\ProxyEnv2.IsolatedTests\Vec\Environment".to_string(),
        is_isolated: true,
        configuration_error: None,
    };
    assert_eq!(
        SingleInstanceScope::event_name_for(&vec_runtime),
        r"Local\ProxyEnv2.UI.Activate.306544AC121991DE8DC42D75A9F5786C"
    );

    // Case and trailing backslash normalization (TrimEnd('\\') + ToUpperInvariant).
    let messy = AppRuntimeOptions {
        data_dir: PathBuf::from(r"c:\temp\proxyenvvec\\"),
        env_sub_key: r"software\proxyenv2.isolatedtests\vec\ENVIRONMENT".to_string(),
        is_isolated: true,
        configuration_error: None,
    };
    assert_eq!(
        SingleInstanceScope::event_name_for(&messy),
        r"Local\ProxyEnv2.UI.Activate.306544AC121991DE8DC42D75A9F5786C"
    );

    let prod = AppRuntimeOptions {
        data_dir: PathBuf::from(r"C:\Some\Other\Dir"),
        env_sub_key: "Whatever".to_string(),
        is_isolated: false,
        configuration_error: None,
    };
    assert_eq!(
        SingleInstanceScope::event_name_for(&prod),
        r"Local\ProxyEnv2.UI.Activate.AB8E18EF4EBEBEDDC0B3152CE9C9006E"
    );
}

#[test]
fn primary_secondary_signal_and_listener_lifecycle() {
    let rt = isolated_runtime("life");
    let (tx, rx) = channel();

    let s1 = SingleInstanceScope::new(&rt);
    assert!(s1.is_primary, "first scope on fresh name is primary");

    let s2 = SingleInstanceScope::new(&rt);
    assert!(!s2.is_primary, "second scope on same name is not primary");

    let (tx_other, _rx_other) = channel();
    assert!(!s2.start_listening(tx_other.clone()), "non-primary start_listening returns false");
    assert!(s1.start_listening(tx.clone()), "primary start_listening succeeds");
    assert!(!s1.start_listening(tx_other), "second start_listening on same scope returns false");

    assert!(s2.signal_existing(), "secondary signal_existing SetEvent succeeds");
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(NativeEvent::ActivateExisting),
        "primary listener delivers ActivateExisting within 2s"
    );

    // AutoReset event can be signaled and consumed repeatedly.
    assert!(s1.signal_existing(), "self SetEvent also works");
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)),
        Ok(NativeEvent::ActivateExisting)
    );

    // Drop primary with active listener: must stop + join quickly and close handle.
    let t0 = Instant::now();
    drop(s1);
    assert!(t0.elapsed() < Duration::from_secs(2), "Drop with listener must not block");

    // s2 still holds its own handle to the kernel event until dropped.
    assert!(s2.signal_existing());
    drop(s2);

    // Both handles closed -> next instance is primary again.
    let s3 = SingleInstanceScope::new(&rt);
    assert!(s3.is_primary, "event name free after all instances Drop");
    drop(s3);
}

#[test]
fn drop_without_listening_or_closed_receiver_releases_event() {
    let rt = isolated_runtime("nolisten");
    let a = SingleInstanceScope::new(&rt);
    assert!(a.is_primary);
    let b = SingleInstanceScope::new(&rt);
    assert!(!b.is_primary);

    // Neither started listening; Drop both in arbitrary order must not hang or leak.
    drop(b);
    drop(a);

    let c = SingleInstanceScope::new(&rt);
    assert!(c.is_primary, "new instance is primary after non-listening scopes dropped");

    // Also cover listener exiting early when channel receiver drops before signal.
    let (tx, rx) = channel();
    assert!(c.start_listening(tx));
    drop(rx);
    assert!(c.signal_existing());
    std::thread::sleep(Duration::from_millis(150));
    drop(c);

    let d = SingleInstanceScope::new(&rt);
    assert!(d.is_primary, "handle closed even after listener self-exited on closed channel");
    drop(d);
}
