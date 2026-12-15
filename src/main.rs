use std::{path::PathBuf, process::ExitCode};

use hkgeotiles_server::{
    Config,
    auth::{MIN_PASSWORD_LEN, hash_password},
    db::{self, Db},
    state::SETTING_PASSWORD_HASH,
};

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let mut config_path = None;
    let mut command = None;
    while let Some(arg) = args.next() {
        if arg == "--config" {
            config_path = Some(PathBuf::from(
                args.next().ok_or("--config requires a path")?,
            ));
        } else if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}"));
        } else if command.replace(arg).is_some() {
            return Err("only one command may be specified".to_owned());
        }
    }
    let config = Config::load(config_path.as_ref())?;
    match command.as_deref().unwrap_or("serve") {
        "serve" => {
            ensure_admin_password_at_startup(&config)?;
            hkgeotiles_server::serve(config, shutdown_signal())
                .await
                .map_err(|e| format!("server failed: {e}"))
        }
        "hash-password" => {
            let password = prompt_password()?;
            let hash = tokio::task::spawn_blocking(move || hash_password(&password))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            println!("{hash}");
            Ok(())
        }
        "set-admin-password" => {
            let password = prompt_password()?;
            let hash = tokio::task::spawn_blocking(move || hash_password(&password))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            let db = Db::open(&config.storage.db_path).map_err(|e| e.to_string())?;
            db.with_conn(|conn| db::set_setting(conn, SETTING_PASSWORD_HASH, &hash))
                .map_err(|e| e.to_string())?;
            println!(
                "Admin password stored in {}",
                config.storage.db_path.display()
            );
            Ok(())
        }
        "migrate" => {
            let db = Db::open(&config.storage.db_path).map_err(|e| e.to_string())?;
            let version = db.with_conn(db::migrate).map_err(|e| e.to_string())?;
            println!("Database schema is at version {version}");
            Ok(())
        }
        other => Err(format!(
            "unknown command `{other}`; expected serve, hash-password, set-admin-password, or migrate"
        )),
    }
}

fn ensure_admin_password_at_startup(config: &Config) -> Result<(), String> {
    if config.auth.admin_password_hash.is_some() {
        return Ok(());
    }

    let db = Db::open(&config.storage.db_path).map_err(|e| e.to_string())?;
    let existing = db
        .with_conn(|conn| db::get_setting(conn, SETTING_PASSWORD_HASH))
        .map_err(|e| e.to_string())?
        .filter(|hash| !hash.trim().is_empty());
    if existing.is_some() {
        return Ok(());
    }

    println!("No admin password is configured.");
    let password = prompt_password()?;
    let hash = hash_password_sync(&password)?;
    db.with_conn(|conn| db::set_setting(conn, SETTING_PASSWORD_HASH, &hash))
        .map_err(|e| e.to_string())?;
    println!(
        "Admin password stored in {}",
        config.storage.db_path.display()
    );
    Ok(())
}

fn hash_password_sync(password: &str) -> Result<String, String> {
    hash_password(password).map_err(|e| e.to_string())
}

fn prompt_password() -> Result<String, String> {
    let password = rpassword::prompt_password("Admin password: ").map_err(|e| e.to_string())?;
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        ));
    }
    Ok(password)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
