use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use matrix_protocol::Platform;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(3);
pub(crate) const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(7);
const OFFLINE_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_RETAINED_CLIENTS: usize = 4096;

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ConnectionStatus {
    Online,
    Offline,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Activity {
    Idle,
    Pending,
    Viewing,
    Controlling,
}

struct Client {
    anonymous_id: Uuid,
    platform: Platform,
    version: String,
    updated_at: SystemTime,
    last_seen: Instant,
    connection: ConnectionStatus,
}

#[derive(Serialize)]
struct ClientStatus<'a> {
    anonymous_id: Uuid,
    platform: Platform,
    version: &'a str,
    connection: ConnectionStatus,
    activity: Activity,
    transferring: bool,
    updated_at: String,
}

#[derive(Default)]
pub(crate) struct Clients(HashMap<Uuid, Client>);

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Filters {
    platform: Option<Platform>,
    connection: Option<ConnectionStatus>,
    activity: Option<Activity>,
    page: Option<usize>,
}

#[derive(Serialize)]
pub(crate) struct ClientPage<'a> {
    clients: Vec<ClientStatus<'a>>,
    page: usize,
    total: usize,
    page_size: usize,
}

impl Clients {
    pub fn connect(&mut self, id: Uuid, platform: Platform, version: String) -> bool {
        if let Some(client) = self.0.get_mut(&id) {
            if client.connection == ConnectionStatus::Online {
                return false;
            }
            client.platform = platform;
            client.version = version;
            client.connection = ConnectionStatus::Online;
            client.updated_at = SystemTime::now();
            client.last_seen = Instant::now();
            return true;
        }

        if self.0.len() >= MAX_RETAINED_CLIENTS {
            let Some(oldest_offline_id) = self
                .0
                .iter()
                .filter(|(_, client)| client.connection == ConnectionStatus::Offline)
                .min_by_key(|(_, client)| client.last_seen)
                .map(|(id, _)| *id)
            else {
                return false;
            };
            self.0.remove(&oldest_offline_id);
        }

        self.0.insert(
            id,
            Client {
                anonymous_id: Uuid::new_v4(),
                platform,
                version,
                updated_at: SystemTime::now(),
                last_seen: Instant::now(),
                connection: ConnectionStatus::Online,
            },
        );
        true
    }

    pub fn heartbeat(&mut self, id: Uuid) {
        if let Some(client) = self.0.get_mut(&id) {
            client.last_seen = Instant::now();
        }
    }

    pub fn disconnect(&mut self, id: Uuid) {
        if let Some(client) = self.0.get_mut(&id) {
            client.connection = ConnectionStatus::Offline;
            client.last_seen = Instant::now();
            client.updated_at = SystemTime::now();
        }
    }

    pub fn expire(&mut self) {
        self.0.retain(|_, client| {
            client.connection == ConnectionStatus::Online
                || client.last_seen.elapsed() < OFFLINE_RETENTION
        });
    }

    pub fn online(&self) -> usize {
        self.0
            .values()
            .filter(|client| client.status() == ConnectionStatus::Online)
            .count()
    }

    pub fn page(&self, filters: Filters) -> ClientPage<'_> {
        const PAGE_SIZE: usize = 25;
        let mut matching: Vec<_> = self
            .0
            .values()
            .filter(|client| {
                filters
                    .platform
                    .is_none_or(|value| value == client.platform)
            })
            .filter_map(|client| {
                let status = client.status();
                (filters.connection.is_none_or(|value| value == status)).then_some((client, status))
            })
            .filter(|_| filters.activity.is_none_or(|value| value == Activity::Idle))
            .collect();
        matching.sort_unstable_by_key(|(client, _)| {
            (std::cmp::Reverse(client.updated_at), client.anonymous_id)
        });
        let total = matching.len();
        let page = filters
            .page
            .unwrap_or(1)
            .clamp(1, total.div_ceil(PAGE_SIZE).max(1));
        let clients = matching
            .into_iter()
            .skip((page - 1) * PAGE_SIZE)
            .take(PAGE_SIZE)
            .map(|(client, connection)| ClientStatus {
                anonymous_id: client.anonymous_id,
                platform: client.platform,
                version: &client.version,
                connection,
                activity: Activity::Idle,
                transferring: false,
                updated_at: DateTime::<Utc>::from(client.updated_at)
                    .format("%Y-%m-%dT%H:%MZ")
                    .to_string(),
            })
            .collect();
        ClientPage {
            clients,
            page,
            total,
            page_size: PAGE_SIZE,
        }
    }
}

impl Client {
    fn status(&self) -> ConnectionStatus {
        if self.last_seen.elapsed() >= HEARTBEAT_TIMEOUT {
            ConnectionStatus::Offline
        } else {
            self.connection
        }
    }
}
