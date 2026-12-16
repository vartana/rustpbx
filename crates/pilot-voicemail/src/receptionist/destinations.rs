use super::{
    Runtime,
    policy::{Profile, Target},
};
use anyhow::{Context, Result, ensure};
use rustpbx::{
    call::{DialStrategy, Location, QueuePlan, apply_queue_hold_music_default},
    models::extension,
    proxy::{
        routing::{QueueDialMode, RouteQueueConfig},
        server::SipServerInner,
    },
};
use sea_orm::{EntityTrait, QueryOrder};
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};

pub(super) struct DestinationPlan {
    pub(super) queue: QueuePlan,
    pub(super) extensions: HashSet<String>,
}

fn valid_extension(value: &str) -> bool {
    (2..=8).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && !matches!(value, "112" | "911" | "933")
}

async fn static_members(server: &SipServerInner, config: &RouteQueueConfig) -> Result<Vec<String>> {
    ensure!(
        !config.strategy.targets.is_empty() && config.strategy.targets.len() <= 32,
        "the receptionist requires a queue with explicit internal members"
    );
    let mut extensions = Vec::new();
    for entry in &config.strategy.targets {
        let target = entry.uri.trim();
        let extension = if let Some((extension, host)) = target
            .strip_prefix("sip:")
            .and_then(|uri| uri.split_once('@'))
        {
            ensure!(
                !host.is_empty()
                    && host
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
                    && server.is_same_realm(host).await,
                "queue members must use the local realm"
            );
            extension
        } else {
            target
        };
        ensure!(
            valid_extension(extension),
            "queue members must be internal extensions"
        );
        if !extensions.iter().any(|existing| existing == extension) {
            extensions.push(extension.to_owned());
        }
    }
    Ok(extensions)
}

impl Runtime {
    fn server(&self) -> Result<std::sync::Arc<SipServerInner>> {
        self.server.upgrade().context("SIP service is unavailable")
    }

    pub(super) async fn destinations(&self) -> Result<Value> {
        let server = self.server()?;
        let extensions = extension::Entity::find()
            .order_by_asc(extension::Column::Extension)
            .all(&self.db)
            .await?
            .into_iter()
            .filter(|model| !model.login_disabled && valid_extension(&model.extension))
            .map(|model| json!({"id": model.extension, "name": model.display_name.unwrap_or(model.extension)}))
            .collect::<Vec<_>>();
        let config = server.proxy_config.load_full();
        let mut queues = Vec::new();
        for (id, queue) in &config.queues {
            if static_members(&server, queue).await.is_ok() {
                queues.push(json!({"id": id, "name": queue.name.as_deref().unwrap_or(id)}));
            }
        }
        queues.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        Ok(json!({ "extensions": extensions, "queues": queues }))
    }

    pub(super) async fn validate_destinations(&self, profile: &Profile) -> Result<()> {
        let available = self.destinations().await?;
        for dest in &profile.destinations {
            let (kind, id) = match &dest.target {
                Target::Extension(id) => ("extensions", id),
                Target::Queue(id) => ("queues", id),
            };
            ensure!(
                available[kind].as_array().is_some_and(|options| options
                    .iter()
                    .any(|option| option["id"].as_str() == Some(id))),
                "an approved destination is missing or has unsupported members"
            );
        }
        Ok(())
    }

    pub(super) async fn destination_plan(&self, target: &Target) -> Result<DestinationPlan> {
        let server = self.server()?;
        let config = server.proxy_config.load_full();
        let (mut queue, candidates, mode) = match target {
            Target::Extension(extension) => {
                ensure!(valid_extension(extension), "invalid extension");
                (
                    QueuePlan {
                        queue_name: format!("receptionist-{extension}"),
                        ring_timeout: Some(Duration::from_secs(20)),
                        ..Default::default()
                    },
                    vec![extension.clone()],
                    QueueDialMode::Sequential,
                )
            }
            Target::Queue(id) => {
                let spec = config.queues.get(id).context("queue unavailable")?;
                let mut queue = spec.to_queue_plan()?;
                queue.queue_name = id.clone();
                (
                    queue,
                    static_members(&server, spec).await?,
                    spec.strategy.mode,
                )
            }
        };
        let mut extensions = HashSet::new();
        let mut dial = Vec::new();
        for extension in candidates {
            let Some(user) = server
                .user_backend
                .get_user(&extension, Some("localhost"), None)
                .await?
            else {
                continue;
            };
            if !user.enabled || user.id == 0 {
                continue;
            }
            let uri = rsipstack::sip::Uri::try_from(format!("sip:{extension}@localhost"))
                .map_err(|_| anyhow::anyhow!("invalid local extension"))?;
            if server.locator.lookup(&uri).await?.is_empty() {
                continue;
            }
            extensions.insert(extension);
            dial.push(Location {
                aor: uri,
                ..Default::default()
            });
        }
        ensure!(!dial.is_empty(), "no eligible registered destination");
        queue.accept_immediately = true;
        queue.pre_answer_audio = false;
        queue.callback = None;
        queue.ring_timeout = Some(
            queue
                .ring_timeout
                .unwrap_or(Duration::from_secs(20))
                .min(Duration::from_secs(45)),
        );
        queue.dial_strategy = Some(match mode {
            QueueDialMode::Sequential => {
                DialStrategy::Sequential(dial.into_iter().map(Into::into).collect())
            }
            QueueDialMode::Parallel => DialStrategy::Parallel(dial),
        });
        apply_queue_hold_music_default(&mut queue, config.queue_wait_music());
        Ok(DestinationPlan { queue, extensions })
    }
}
