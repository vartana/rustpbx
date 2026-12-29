mod greeting;
mod inbox;
mod message;
mod phone_inbox;
mod receptionist;
mod silence;
mod store;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use axum::Router;
use rsipstack::sip::{Request, StatusCode};
use rustpbx::{
    addons::{Addon, SidebarItem},
    app::AppState,
    branding::{BrandContext, BrandingProvider},
    call::{
        DEFAULT_QUEUE_HOLD_AUDIO, DialStrategy, Dialplan, DialplanFlow, FailureAction,
        QueueFallbackAction, QueueHoldConfig, QueuePlan, TransactionCookie, TransferEndpoint,
        TrunkContext,
        app::{ApplicationContext, CallApp},
    },
    config::Config,
    console::ConsoleState,
    proxy::{
        call::{DialplanInspector, DialplanVerdict},
        routing::{
            inspector_stack::OrderedDialplanInspector,
            stack::{EvalMode, RoutingPhase},
        },
        server::SipServerInner,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    any::Any,
    path::PathBuf,
    sync::{Arc, RwLock, Weak},
    time::Duration,
};
use store::{Mailbox, SECONDS_PER_RING, Store};

const ADDON: &str = "pilot_voicemail";
pub const PAGE: &str = "/pilot-voicemail";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    storage_dir: PathBuf,
    group_extension: String,
    group_inbound: Option<GroupInbound>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupInbound {
    trunk: String,
    did: String,
}

struct Runtime {
    store: Arc<Store>,
    options: Options,
    server: Weak<SipServerInner>,
    greeting: String,
    phone_grants: phone_inbox::Grants,
}

#[derive(Clone, Default)]
struct VoicemailAddon {
    runtime: Arc<RwLock<Option<Arc<Runtime>>>>,
}

impl VoicemailAddon {
    fn current(&self) -> Option<Arc<Runtime>> {
        self.runtime
            .read()
            .expect("voicemail runtime lock poisoned")
            .clone()
    }
}

struct RayaBranding;

impl BrandingProvider for RayaBranding {
    fn brand(&self) -> BrandContext {
        const MARK: &str = "/static/branding/rayahq-mark.svg";
        BrandContext {
            site_name: "RayaHQ".into(),
            logo_mini_url: MARK.into(),
            favicon_url: MARK.into(),
            login_title: "Sign in to RayaHQ".into(),
            ..Default::default()
        }
    }
}

#[async_trait]
impl Addon for VoicemailAddon {
    fn branding(&self) -> Option<Arc<dyn BrandingProvider>> {
        Some(Arc::new(RayaBranding))
    }
    fn router(&self, _: AppState) -> Option<Router> {
        None
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
    fn id(&self) -> &'static str {
        ADDON
    }
    fn name(&self) -> &'static str {
        "Pilot Voicemail"
    }
    fn description(&self) -> &'static str {
        "Voicemail for extensions 9901 and 9902 and their shared ring group"
    }

    async fn initialize(&self, state: AppState) -> Result<()> {
        let options: Options = state
            .addon_config(ADDON)
            .context("missing [addons.pilot_voicemail]")?
            .clone()
            .try_into()?;
        ensure!(
            (2..=6).contains(&options.group_extension.len())
                && options.group_extension.bytes().all(|b| b.is_ascii_digit())
                && !store::EXTENSIONS.contains(&options.group_extension.as_str())
                && !matches!(options.group_extension.as_str(), "911" | "933" | "112"),
            "group_extension must be a separate non-emergency short extension"
        );
        if let Some(inbound) = &options.group_inbound {
            ensure!(
                !inbound.trunk.trim().is_empty() && normalize_did(&inbound.did).is_some(),
                "group_inbound requires a named trunk and a US E.164 DID"
            );
        }
        let store = Arc::new(Store::open(options.storage_dir.clone()).await?);
        let greeting = store::greeting_from_embedded(
            &options.storage_dir,
            include_bytes!("../assets/default-greeting.wav"),
        )
        .await?
        .to_str()
        .context("voicemail greeting path must be UTF-8")?
        .to_owned();
        let runtime = Arc::new(Runtime {
            options,
            store,
            server: Arc::downgrade(&state.sip_server.inner),
            greeting,
            phone_grants: phone_inbox::Grants::from_env(),
        });
        *self
            .runtime
            .write()
            .expect("voicemail runtime lock poisoned") = Some(runtime);
        Ok(())
    }

    fn sidebar_items(&self, state: AppState) -> Vec<SidebarItem> {
        state.console.as_ref().map(|console| vec![SidebarItem {
            name: "Pilot Voicemail".into(), name_key: Some("Pilot Voicemail".into()),
            icon: r#"<svg class="size-5" viewBox="0 0 24 24" fill="none" stroke="currentColor"><circle cx="6" cy="12" r="4"/><circle cx="18" cy="12" r="4"/><path d="M6 16h12"/></svg>"#.into(),
            url: format!("{}{PAGE}", console.base_path().trim_end_matches('/')),
            permission: None,
        }]).unwrap_or_default()
    }

    fn console_page_routes(&self, _: &ConsoleState) -> Option<Router<Arc<ConsoleState>>> {
        Some(inbox::pages(self.clone()))
    }

    fn template_dir(&self) -> Option<String> {
        let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/templates");
        assets
            .is_dir()
            .then(|| assets.to_string_lossy().into_owned())
    }

    fn console_api_routes(&self, _: &ConsoleState) -> Option<Router<Arc<ConsoleState>>> {
        Some(inbox::api(self.clone()))
    }

    fn console_public_api_routes(&self, _: &ConsoleState) -> Option<Router<Arc<ConsoleState>>> {
        // The native inbox authenticates separately from console sessions.
        Some(phone_inbox::api(self.clone()))
    }

    fn dialplan_inspector_entry(&self, _: &Config) -> Option<OrderedDialplanInspector> {
        Some(OrderedDialplanInspector::new(
            ADDON,
            RoutingPhase::PostRoute,
            50,
            EvalMode::PreRoute,
            Box::new(self.clone()),
        ))
    }

    async fn build_call_app(
        &self,
        name: &str,
        params: Option<Value>,
        _: &ApplicationContext,
    ) -> Option<Box<dyn CallApp>> {
        let runtime = self.current()?;
        if !matches!(name, ADDON | "voicemail") {
            return None;
        }
        let mailbox = Mailbox::from_key(params.as_ref()?.get("extension")?.as_str()?)?;
        Some(Box::new(message::MessageApp::new(
            Arc::clone(&runtime.store),
            mailbox,
            runtime.greeting.clone(),
        )))
    }
}

fn normalize_did(value: &str) -> Option<&str> {
    let digits = value.strip_prefix('+').unwrap_or(value);
    let digits = if digits.len() == 11 {
        digits.strip_prefix('1')?
    } else {
        digits
    };
    (digits.len() == 10 && digits.bytes().all(|digit| digit.is_ascii_digit())).then_some(digits)
}

async fn routed_mailbox(server: &SipServerInner, dialplan: &Dialplan) -> Option<Mailbox> {
    if dialplan.call_forwarding.is_some() || dialplan.busy_wait.is_some() {
        return None;
    }
    let DialplanFlow::Targets(strategy) = &dialplan.flow else {
        return None;
    };
    let mut mailbox = None;
    for target in strategy.locations() {
        let uri = target.registered_aor.as_ref().unwrap_or(&target.aor);
        let candidate = match uri.user()? {
            "9901" => Mailbox::One,
            "9902" => Mailbox::Two,
            _ => return None,
        };
        if mailbox.is_some_and(|known| known != candidate)
            || !server.is_same_realm(&uri.host().to_string()).await
        {
            return None;
        }
        mailbox = Some(candidate);
    }
    mailbox
}

#[async_trait]
impl DialplanInspector for VoicemailAddon {
    async fn inspect_dialplan(
        &self,
        mut dialplan: Dialplan,
        cookie: &TransactionCookie,
        original: &Request,
    ) -> DialplanVerdict {
        let Some(runtime) = self.current() else {
            return dialplan.into();
        };
        let Some(server) = runtime.server.upgrade() else {
            return dialplan.into();
        };
        let original_uri = &original.uri;
        let Some(destination) = original_uri.user() else {
            return dialplan.into();
        };

        let mailbox = if let Some(trunk) = cookie.get_extension::<TrunkContext>() {
            match &runtime.options.group_inbound {
                Some(group)
                    if trunk.name == group.trunk
                        && normalize_did(destination) == normalize_did(&group.did) =>
                {
                    Mailbox::Group
                }
                _ => {
                    // Follow the PBX's already-resolved carrier route. In
                    // particular, the dialed DID need not equal the local
                    // extension, and a bare local AoR is valid when offline.
                    let Some(extension) = routed_mailbox(&server, &dialplan).await else {
                        return dialplan.into();
                    };
                    extension
                }
            }
        } else {
            if !matches!(dialplan.flow, DialplanFlow::Targets(_))
                || dialplan.call_forwarding.is_some()
                || !cookie
                    .get_user()
                    .is_some_and(|user| user.id != 0 && user.enabled)
                || !server.is_same_realm(&original_uri.host().to_string()).await
            {
                return dialplan.into();
            }
            match destination {
                "9901" => Mailbox::One,
                "9902" => Mailbox::Two,
                group if group == runtime.options.group_extension => Mailbox::Group,
                _ => return dialplan.into(),
            }
        };

        let settings = runtime.store.settings(mailbox).await;
        if !settings.enabled && mailbox != Mailbox::Group {
            dialplan.voicemail_enabled = false;
            return dialplan.into();
        }

        let mut contacts = Vec::new();
        for member in mailbox.members() {
            // RustPBX canonicalizes local registration realms to localhost.
            // The carrier Request-URI's host and port do not identify a phone.
            match server
                .locator
                .active_bindings(member, Some("localhost"))
                .await
            {
                Ok(locations) => contacts.extend(locations),
                Err(error) => {
                    tracing::warn!(%error, extension = member, "voicemail target lookup failed")
                }
            }
        }

        if contacts.is_empty() && settings.enabled {
            dialplan.flow = DialplanFlow::Application {
                app_name: ADDON.into(),
                app_params: Some(json!({ "extension": mailbox.key() })),
                auto_answer: false,
            };
        } else {
            let fallback = if settings.enabled {
                FailureAction::Transfer(TransferEndpoint::Voicemail(mailbox.key().into()))
            } else {
                FailureAction::Hangup {
                    code: Some(StatusCode::TemporarilyUnavailable),
                    reason: Some("Call group unavailable".into()),
                }
            };
            let strategy = DialStrategy::Parallel(contacts);
            dialplan.flow = DialplanFlow::Queue {
                plan: QueuePlan {
                    pre_answer_audio: true,
                    hold: Some(
                        QueueHoldConfig::default().with_audio_file(DEFAULT_QUEUE_HOLD_AUDIO.into()),
                    ),
                    dial_strategy: Some(strategy),
                    ring_timeout: Some(Duration::from_secs(
                        u64::from(settings.rings) * SECONDS_PER_RING,
                    )),
                    fallback: Some(QueueFallbackAction::Failure(fallback)),
                    label: Some(mailbox.title().into()),
                    queue_name: format!("pilot-{}", mailbox.key()),
                    ..Default::default()
                },
                next: Box::new(DialplanFlow::Targets(DialStrategy::Sequential(Vec::new()))),
            };
        }
        dialplan.max_ring_time = None;
        dialplan.voicemail_enabled = false;
        // An explicit sample rate makes RustPBX write browser-compatible PCM.
        dialplan
            .recording
            .option
            .get_or_insert_default()
            .samplerate
            .get_or_insert(8000);
        DialplanVerdict::Final(dialplan)
    }
}

fn main() -> Result<()> {
    rustpbx::builder::main_with_addons(vec![
        Arc::new(VoicemailAddon::default()),
        Arc::new(receptionist::ReceptionistAddon::default()),
    ])
}
