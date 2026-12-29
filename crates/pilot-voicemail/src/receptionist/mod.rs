mod call;
mod capture;
mod console;
mod destinations;
mod policy;
mod speech;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use axum::Router;
use policy::Profile;
use rustpbx::{
    addons::{Addon, SidebarItem},
    app::AppState,
    call::app::{ApplicationContext, CallApp},
    console::ConsoleState,
    proxy::server::SipServerInner,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use speech::Speech;
use std::{
    any::Any,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, RwLock, Weak},
};
use uuid::Uuid;

const ID: &str = "ai_receptionist";
const PAGE: &str = "/ai-receptionist";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    storage_dir: PathBuf,
    speech_endpoint: String,
    #[serde(default = "default_concurrency")]
    concurrency: usize,
}

fn default_concurrency() -> usize {
    1
}

#[derive(Default, Deserialize, Serialize)]
struct Published {
    profile: Profile,
    #[serde(default)]
    greeting: Vec<u8>,
    #[serde(default)]
    fallback: Vec<u8>,
    #[serde(default)]
    follow_up: Vec<u8>,
    #[serde(default)]
    goodbye: Vec<u8>,
}

struct Runtime {
    speech: Speech,
    storage: PathBuf,
    server: Weak<SipServerInner>,
    db: sea_orm::DatabaseConnection,
    current: RwLock<Arc<Published>>,
    save_lock: tokio::sync::Mutex<()>,
    listeners: Arc<tokio::sync::Semaphore>,
}

impl Runtime {
    fn published(&self) -> Arc<Published> {
        self.current
            .read()
            .expect("receptionist state lock poisoned")
            .clone()
    }

    async fn save(&self, profile: Profile) -> Result<()> {
        profile.validate()?;
        let _save = self.save_lock.lock().await;
        let mut next = Published {
            profile,
            ..Published::default()
        };
        if next.profile.enabled {
            self.validate_destinations(&next.profile).await?;
            ensure!(
                self.speech
                    .voices()
                    .await?
                    .iter()
                    .any(|voice| voice.id == next.profile.voice_id),
                "select an available Voice Studio voice"
            );
            next.greeting = self
                .speech
                .synthesize(&next.profile.voice_id, &next.profile.greeting)
                .await?;
            next.fallback = self
                .speech
                .synthesize(&next.profile.voice_id, &next.profile.fallback_message)
                .await?;
            let conversation = &next.profile.conversation;
            if !conversation.follow_up.trim().is_empty() {
                next.follow_up = self
                    .speech
                    .synthesize(&next.profile.voice_id, &conversation.follow_up)
                    .await?;
            }
            if !conversation.goodbye.trim().is_empty() {
                next.goodbye = self
                    .speech
                    .synthesize(&next.profile.voice_id, &conversation.goodbye)
                    .await?;
            }
        }

        let bytes = serde_json::to_vec(&next)?;
        let temporary = self.storage.join(format!("publish-{}.tmp", Uuid::new_v4()));
        let path = self.storage.join("published.json");
        let result = async {
            use tokio::io::AsyncWriteExt;
            let mut file = tokio::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temporary)
                .await?;
            file.write_all(&bytes).await?;
            file.sync_all().await?;
            tokio::fs::rename(&temporary, path).await
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&temporary).await;
        }
        result?;
        *self
            .current
            .write()
            .expect("receptionist state lock poisoned") = Arc::new(next);
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct ReceptionistAddon {
    runtime: Arc<RwLock<Option<Arc<Runtime>>>>,
}

impl ReceptionistAddon {
    fn current(&self) -> Option<Arc<Runtime>> {
        self.runtime
            .read()
            .expect("receptionist runtime lock poisoned")
            .clone()
    }
}

#[async_trait]
impl Addon for ReceptionistAddon {
    fn id(&self) -> &'static str {
        ID
    }
    fn name(&self) -> &'static str {
        "AI Receptionist"
    }
    fn description(&self) -> &'static str {
        "Self-hosted call routing and approved business answers"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn router(&self, _: AppState) -> Option<Router> {
        None
    }

    async fn initialize(&self, state: AppState) -> Result<()> {
        let options: Options = state
            .addon_config(ID)
            .context("missing [addons.ai_receptionist]")?
            .clone()
            .try_into()?;
        let endpoint =
            std::env::var("AI_RECEPTIONIST_SPEECH_ENDPOINT").unwrap_or(options.speech_endpoint);
        let speech = Speech::new(
            &endpoint,
            std::env::var("AI_RECEPTIONIST_SPEECH_TOKEN")
                .context("missing AI_RECEPTIONIST_SPEECH_TOKEN")?,
            options.concurrency,
        )?;
        tokio::fs::create_dir_all(&options.storage_dir).await?;
        let current = match tokio::fs::read(options.storage_dir.join("published.json")).await {
            Ok(data) => {
                let published: Published = serde_json::from_slice(&data)
                    .map_err(|_| anyhow::anyhow!("invalid saved receptionist profile"))?;
                published.profile.validate()?;
                published
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Published::default(),
            Err(error) => return Err(error.into()),
        };
        *self
            .runtime
            .write()
            .expect("receptionist runtime lock poisoned") = Some(Arc::new(Runtime {
            speech,
            storage: options.storage_dir,
            server: Arc::downgrade(&state.sip_server.inner),
            db: state.db().clone(),
            current: RwLock::new(Arc::new(current)),
            save_lock: tokio::sync::Mutex::new(()),
            listeners: Arc::new(tokio::sync::Semaphore::new(options.concurrency)),
        }));
        Ok(())
    }

    fn sidebar_items(&self, state: AppState) -> Vec<SidebarItem> {
        let Some(console) = state.console.as_ref() else {
            return Vec::new();
        };
        vec![SidebarItem {
            name: self.name().into(),
            name_key: Some(self.name().into()),
            icon: r#"<svg class="size-5" viewBox="0 0 24 24" fill="none" stroke="currentColor"><path d="M4 14v-2a8 8 0 0 1 16 0v2M4 14a2 2 0 0 1 2-2h1v6H6a2 2 0 0 1-2-2Zm16 0a2 2 0 0 0-2-2h-1v6h1a2 2 0 0 0 2-2Z"/></svg>"#.into(),
            url: format!("{}{PAGE}", console.base_path().trim_end_matches('/')),
            permission: None,
        }]
    }

    fn console_page_routes(&self, _: &ConsoleState) -> Option<Router<Arc<ConsoleState>>> {
        Some(console::pages(self.clone()))
    }

    fn console_api_routes(&self, _: &ConsoleState) -> Option<Router<Arc<ConsoleState>>> {
        Some(console::api(self.clone()))
    }

    fn template_dir(&self) -> Option<String> {
        let templates = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/templates");
        templates
            .is_dir()
            .then(|| templates.to_string_lossy().into_owned())
    }

    async fn build_call_app(
        &self,
        name: &str,
        _: Option<Value>,
        _: &ApplicationContext,
    ) -> Option<Box<dyn CallApp>> {
        if name != ID {
            return None;
        }
        let runtime = self.current()?;
        let published = runtime.published();
        Some(Box::new(call::ReceptionCall::new(runtime, published)))
    }
}
