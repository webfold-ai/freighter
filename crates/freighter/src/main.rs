use anyhow::Context;
use clap::Parser;

cfg_if::cfg_if! {
    if #[cfg(feature = "filesystem-index-backend")] {
        use freighter_fs_index::FsIndexProvider as SelectedIndexProvider;
    } else if #[cfg(feature = "postgresql-index-backend")] {
        use freighter_pg_index::PgIndexProvider as SelectedIndexProvider;
    } else {
        compile_error!("Use cargo features to select an index backend");
    }
}
cfg_if::cfg_if! {
    if #[cfg(feature = "filesystem-auth-backend")] {
        use freighter_auth::fs_backend::FsAuthProvider as SelectedAuthProvider;
    } else if #[cfg(feature = "cloudflare-auth-backend")] {
        use freighter_auth::cf_backend::CfAuthProvider as SelectedAuthProvider;
    } else if #[cfg(feature = "yes-auth-backend")] {
        use freighter_auth::yes_backend::YesAuthProvider as SelectedAuthProvider;
    } else {
        use freighter_auth::no_backend::NoAuthProvider as SelectedAuthProvider;
    }
}
cfg_if::cfg_if! {
    if #[cfg(any(feature = "filesystem-auth-backend", feature = "cloudflare-auth-backend"))] {
        const AUTH_ACCEPTS_ANY_HEADER: bool = false;
    } else if #[cfg(feature = "yes-auth-backend")] {
        // the `yes` backend accepts any Authorization header
        const AUTH_ACCEPTS_ANY_HEADER: bool = true;
    } else {
        const AUTH_ACCEPTS_ANY_HEADER: bool = false;
    }
}
use freighter_storage::s3_client::S3StorageProvider;
use metrics_exporter_prometheus::PrometheusBuilder;
use std::fs::read_to_string;
use tokio::net::TcpListener;

mod cli;
mod config;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    let args = cli::FreighterArgs::parse();

    #[cfg(feature = "oci")]
    if let Some(cli::Command::Sync(sync_args)) = &args.command {
        return sync_command(sync_args).await;
    }
    #[cfg(feature = "oci")]
    let config_path = args.config.clone().context("--config is required")?;
    #[cfg(not(feature = "oci"))]
    let config_path = args.config.clone();

    let config: config::Config<SelectedIndexProvider, SelectedAuthProvider> = serde_yaml::from_str(
        &read_to_string(config_path)
            .context("Failed to read config file from disk, is it present?")?,
    )
    .context("Failed to deserialize config file, please make sure its in the right format")?;

    let config::Config {
        service,
        index_config,
        auth_config,
        store,
    } = config;

    if args.private_registry {
        anyhow::ensure!(
            service.address.ip().is_loopback() && service.metrics_address.ip().is_loopback(),
            "private registry requires loopback registry and metrics listeners"
        );
        anyhow::ensure!(
            service.auth_required,
            "private registry requires authenticated index and download access"
        );
    }

    let oci = service.oci.clone();
    freighter_server::check_oci_startup(
        &oci,
        service.auth_required,
        cfg!(feature = "oci"),
        AUTH_ACCEPTS_ANY_HEADER,
    )
    .map_err(anyhow::Error::msg)?;

    PrometheusBuilder::new()
        .with_http_listener(service.metrics_address)
        .set_buckets(&[
            100e-6, 500e-6, 1e-3, 5e-3, 1e-2, 5e-2, 1e-1, 2e-1, 3e-1, 4e-1, 5e-1, 6e-1, 7e-1, 8e-1,
            9e-1, 1.0, 5.0, 10.0,
        ])
        .context("Failed to set buckets for prometheus")?
        .install()
        .context("Failed to install prometheus exporter")?;

    let addr = service.address;

    let index_client =
        SelectedIndexProvider::new(index_config).context("Failed to construct index client")?;

    let storage_client = S3StorageProvider::new(
        &store.name,
        &store.endpoint_url,
        &store.region,
        &store.access_key_id.unwrap_or_else(|| {
            std::env::var("FREIGHTER_STORE_BUCKET_KEY_ID")
                .expect("Failed to find store bucket key id in environment variable or config")
        }),
        &store.access_key_secret.unwrap_or_else(|| {
            std::env::var("FREIGHTER_STORE_BUCKET_KEY_SECRET")
                .expect("Failed to find store bucket key secret in environment variable or config")
        }),
    );
    let auth_client =
        SelectedAuthProvider::new(auth_config).context("Failed to initialize auth client")?;

    #[cfg(feature = "oci")]
    let oci_registry = if oci.enabled {
        let dir = oci
            .data_dir
            .as_deref()
            .context("service.oci.data_dir is required when service.oci.enabled is true")?;
        let registry = freighter_server::oci::open_registry(dir).map_err(anyhow::Error::msg)?;
        let guard = freighter_oci_proxy::GuardConfig::load(oci.proxy_file.as_deref(), oci.admission_file.as_deref()).map_err(anyhow::Error::msg)?;
        tracing::info!(policy = ?freighter_oci_proxy::describe(&guard), "OCI admission control and proxy cache");
        let cache = if guard.has_proxy() { Some(freighter_server::oci::open_cache_registry(&dir.join("proxy-cache")).map_err(anyhow::Error::msg)?) } else { None };
        Some(freighter_oci_proxy::guard(registry, cache, guard).map_err(anyhow::Error::msg)?)
    } else {
        None
    };
    let router = freighter_server::router_with(
        service,
        Box::new(index_client),
        Box::new(storage_client),
        Box::new(auth_client),
        |state| {
            #[cfg(feature = "oci")]
            if let Some(registry) = oci_registry {
                return freighter_server::oci::from_parts(registry, state);
            }
            let _ = state;
            axum::Router::new()
        },
    );

    tracing::info!(
        ?addr,
        oci_enabled = oci.enabled,
        "Starting freighter instance with {} index and {} auth",
        std::any::type_name::<SelectedIndexProvider>(),
        std::any::type_name::<SelectedAuthProvider>()
    );

    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, router.into_make_service())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("Freighter server exited with error")?;

    tracing::info!("Completed graceful shutdown");

    Ok(())
}

// Based on: https://github.com/tokio-rs/axum/blob/main/examples/graceful-shutdown/src/main.rs
async fn shutdown_signal() {
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal;

        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    terminate.await;

    tracing::info!("SIGTERM received, beginning graceful shutdown");
}

/// `freighter sync`: mirror images into a Freighter OCI registry. Exits with 0 (clean), 1 (some failed or a pin did not
/// verify) or 2 (all failed); a refused config exits 3 before any network request.
#[cfg(feature = "oci")]
async fn sync_command(args: &cli::SyncArgs) -> anyhow::Result<()> {
    use freighter_oci_sync as sync;

    let text = read_to_string(&args.config).context("Failed to read the sync config file")?;
    let validated = match sync::parse_config(&text).and_then(sync::validate) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("freighter sync: refused: {e}");
            std::process::exit(3);
        }
    };
    if args.check {
        println!("freighter sync: config ok (no network request was made)");
        return Ok(());
    }
    let shutdown = sync::ShutdownSignal::new();
    let result = tokio::select! {
        result = sync::run(validated, &shutdown) => result,
        () = async {
            shutdown_signal().await;
            shutdown.trigger();
            std::future::pending::<()>().await;
        } => unreachable!("the signal branch never completes"),
    };
    let result = result.map_err(anyhow::Error::new)?;
    for line in sync::summary_lines(&result) {
        println!("{line}");
    }
    std::process::exit(result.exit_code());
}
