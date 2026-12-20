mod assistance;
mod clients;
mod control;
mod deployment;
mod release;
mod screen;
#[cfg(test)]
mod tests;
mod web;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use matrix_protocol::InstanceInfo;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use deployment::Deployment;
use release::Catalog;

const MAX_CONTROL_CONNECTIONS: usize = 256;
const RELEASE_VERSION: &str = env!("CARGO_PKG_VERSION");

struct ServerState {
    instance: InstanceInfo,
    release: Option<Catalog>,
    download_page: String,
    admin_hosts: Vec<http::uri::Authority>,
    clients: Mutex<clients::Clients>,
    assistance: Mutex<assistance::Assistance>,
    control_slots: Arc<Semaphore>,
    screen_slots: Arc<Semaphore>,
}

impl ServerState {
    fn new(deployment: &Deployment) -> Result<Arc<Self>> {
        let release = deployment
            .settings
            .release
            .as_ref()
            .map(|settings| {
                Catalog::prepare(
                    settings,
                    &deployment.settings.data_dir,
                    &deployment.binding(),
                )
            })
            .transpose()
            .context("client release preparation failed")?;
        let mut instance = deployment.instance_info();
        if let Some(release) = &release {
            instance.release_version.clone_from(&release.version);
        }
        Ok(Arc::new(Self {
            instance,
            release,
            download_page: deployment
                .settings
                .public_base_url
                .join("/download/")
                .expect("validated HTTPS base URL")
                .to_string(),
            admin_hosts: deployment.admin_hosts.clone(),
            clients: Mutex::new(clients::Clients::default()),
            assistance: Mutex::new(assistance::Assistance::default()),
            control_slots: Arc::new(Semaphore::new(MAX_CONTROL_CONNECTIONS)),
            screen_slots: Arc::new(Semaphore::new(32)),
        }))
    }

    fn release_health(&self) -> &'static str {
        self.release
            .as_ref()
            .map_or("packages_pending", Catalog::health)
    }

    fn clients(&self) -> std::sync::MutexGuard<'_, clients::Clients> {
        self.clients.lock().expect("client registry lock poisoned")
    }

    fn assistance(&self) -> std::sync::MutexGuard<'_, assistance::Assistance> {
        self.assistance
            .lock()
            .expect("assistance registry lock poisoned")
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let config = args
        .next()
        .map_or_else(|| PathBuf::from("server.toml"), PathBuf::from);
    ensure!(args.next().is_none(), "usage: matrix-server [server.toml]");

    let deployment = Deployment::load(&config)?;
    let state = ServerState::new(&deployment)?;
    let public = TcpListener::bind(deployment.settings.public_listen)
        .await
        .context("cannot bind public listener")?;
    let admin = TcpListener::bind(deployment.settings.admin_listen)
        .await
        .context("cannot bind admin listener")?;
    println!(
        "Matrix server {RELEASE_VERSION} listening on {} (public) and {} (admin)",
        public.local_addr()?,
        admin.local_addr()?
    );

    let expire_clients = async {
        let mut timer = tokio::time::interval(clients::PING_INTERVAL);
        loop {
            timer.tick().await;
            state.clients().expire();
            state.assistance().expire();
        }
    };

    tokio::select! {
        result = axum::serve(public, web::public_router(state.clone())) => result?,
        result = axum::serve(admin, web::admin_router(state.clone())) => result?,
        result = tokio::signal::ctrl_c() => result.context("cannot listen for shutdown signal")?,
        _ = expire_clients => (),
    }
    Ok(())
}
