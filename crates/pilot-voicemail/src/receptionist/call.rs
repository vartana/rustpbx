use super::{ID, Published, Runtime, capture, policy::Decision};
use anyhow::Result;
use async_trait::async_trait;
use rustpbx::call::{
    DialStrategy, FailureAction, QueueFallbackAction,
    app::{
        AppAction, AppEvent, ApplicationContext, ApplicationMedia, CallApp, CallAppType,
        CallController, ExitReason, LocalAgentTargets,
        queue::{QueueApp, QueueConfig},
    },
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

const PLAYBACK_TIMEOUT: &str = "receptionist_playback_timeout";
const MAX_TURNS: u8 = 4;

struct Playback {
    track: String,
    path: PathBuf,
    end: PlaybackEnd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaybackEnd {
    Listen,
    Answered,
    Hangup,
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(super) struct ReceptionCall {
    runtime: Arc<Runtime>,
    published: Arc<Published>,
    playback: Option<Playback>,
    media: Option<ApplicationMedia>,
    queue: Option<QueueApp>,
    extensions: Option<rustpbx::proxy::proxy_call::session_hooks::SessionExtensions>,
    clarified: bool,
    answered: bool,
    fallback: bool,
    turns: u8,
    attempted: Option<String>,
    listener: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl ReceptionCall {
    pub(super) fn new(runtime: Arc<Runtime>, published: Arc<Published>) -> Self {
        Self {
            runtime,
            published,
            playback: None,
            media: None,
            queue: None,
            extensions: None,
            clarified: false,
            answered: false,
            fallback: false,
            turns: 0,
            attempted: None,
            listener: None,
        }
    }

    async fn play(
        &mut self,
        audio: &[u8],
        end: PlaybackEnd,
        ctrl: &mut CallController,
    ) -> Result<AppAction> {
        let path =
            std::env::temp_dir().join(format!("rustpbx-receptionist-{}.wav", Uuid::new_v4()));
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .await?;
        let mut playback = Playback {
            track: String::new(),
            path,
            end,
        };
        file.write_all(audio).await?;
        drop(file);
        playback.track = ctrl
            .play_audio(playback.path.to_string_lossy(), false)
            .await?
            .track_id()
            .to_owned();
        self.playback = Some(playback);
        ctrl.set_timeout(PLAYBACK_TIMEOUT, Duration::from_secs(25));
        Ok(AppAction::Continue)
    }

    async fn start_fallback(&mut self, ctrl: &mut CallController) -> Result<AppAction> {
        if self.fallback {
            return Ok(hangup());
        }
        self.fallback = true;
        self.listener.take();
        let published = self.published.clone();
        if published.fallback.is_empty() {
            return Ok(hangup());
        }
        self.play(&published.fallback, PlaybackEnd::Listen, ctrl)
            .await
    }

    async fn play_prompt(
        &mut self,
        text: &str,
        cached: &[u8],
        end: PlaybackEnd,
        ctrl: &mut CallController,
    ) -> Result<Option<AppAction>> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        if !cached.is_empty() {
            return self.play(cached, end, ctrl).await.map(Some);
        }
        // Profiles saved before conversation settings have no cached audio.
        let audio = self
            .runtime
            .speech
            .synthesize(&self.published.profile.voice_id, text)
            .await;
        match audio {
            Ok(audio) => self.play(&audio, end, ctrl).await.map(Some),
            Err(_) => Ok(None),
        }
    }

    async fn goodbye(&mut self, ctrl: &mut CallController) -> Result<AppAction> {
        self.listener.take();
        let published = self.published.clone();
        self.play_prompt(
            &published.profile.conversation.goodbye,
            &published.goodbye,
            PlaybackEnd::Hangup,
            ctrl,
        )
        .await
        .map(|action| action.unwrap_or_else(hangup))
    }

    async fn dial(
        &mut self,
        id: &str,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> Result<AppAction> {
        let latest = self.runtime.published();
        let target = self.published.profile.target(id);
        if target.is_none()
            || !latest.profile.enabled
            || target != latest.profile.target(id)
            || self.attempted.as_deref() == Some(id)
        {
            return self.start_fallback(ctrl).await;
        }
        self.attempted = Some(id.to_owned());
        self.listener.take();
        let Ok(mut plan) = self
            .runtime
            .destination_plan(target.expect("checked target"))
            .await
        else {
            return self.start_fallback(ctrl).await;
        };
        plan.queue.fallback = Some(QueueFallbackAction::Failure(FailureAction::Hangup {
            code: None,
            reason: None,
        }));
        let config = QueueConfig {
            name: plan.queue.display_queue_id(),
            accept_immediately: true,
            hold: plan.queue.hold.clone(),
            fallback: plan.queue.fallback.clone(),
            ring_timeout: plan.queue.ring_timeout,
            voice_prompts: plan.queue.voice_prompts.clone(),
            max_wait_secs: 60,
            max_retries: 0,
            ..QueueConfig::default()
        };
        ctx.session_extensions
            .write()
            .insert(LocalAgentTargets(plan.extensions));
        let sequential = matches!(plan.queue.dial_strategy, Some(DialStrategy::Sequential(_)));
        let mut queue =
            QueueApp::new(plan.queue, config).with_call_id(ctx.call_info.session_id.clone());
        if let Some(registry) = self
            .runtime
            .server
            .upgrade()
            .and_then(|server| server.agent_registry.clone())
        {
            queue = queue.with_agent_registry(registry);
        }
        let mut action = queue.on_enter(ctrl, ctx).await;
        if sequential && matches!(action, Ok(AppAction::Continue)) {
            action = queue
                .on_external_event(
                    AppEvent::Custom {
                        name: "dial_next_agent".into(),
                        data: serde_json::json!({}),
                    },
                    ctrl,
                    ctx,
                )
                .await;
        }
        self.queue = Some(queue);
        self.queue_result(action, ctrl).await
    }

    async fn queue_result(
        &mut self,
        result: Result<AppAction>,
        ctrl: &mut CallController,
    ) -> Result<AppAction> {
        match result {
            Ok(AppAction::Continue) => Ok(AppAction::Continue),
            Ok(AppAction::Exit) => Ok(AppAction::Exit),
            _ => {
                if let Some(mut queue) = self.queue.take() {
                    let _ = queue.on_exit(ExitReason::Normal).await;
                }
                self.start_fallback(ctrl).await
            }
        }
    }

    async fn interaction(
        &mut self,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> Result<AppAction> {
        if self.turns >= MAX_TURNS {
            return if self.answered {
                self.goodbye(ctrl).await
            } else {
                self.start_fallback(ctrl).await
            };
        }
        self.turns += 1;
        let media = ctx
            .session_extensions
            .read()
            .get::<ApplicationMedia>()
            .cloned();
        let Some(media) = media.or_else(|| self.media.clone()) else {
            return self.start_fallback(ctrl).await;
        };
        let wav = tokio::select! {
            _ = media.cancelled() => return Ok(AppAction::Exit),
            wav = capture::listen(
                &media,
                Duration::from_secs(u64::from(self.published.profile.conversation.silence_seconds)),
            ) => wav,
        };
        let wav = match wav {
            Ok(capture::Capture::Speech(wav)) => wav,
            Ok(capture::Capture::Ended) => return Ok(AppAction::Exit),
            Ok(capture::Capture::Silence) if self.answered => return self.goodbye(ctrl).await,
            _ => return self.start_fallback(ctrl).await,
        };
        let transcript = tokio::select! {
            _ = media.cancelled() => return Ok(AppAction::Exit),
            result = self.runtime.speech.transcribe(wav) => result,
        };
        let Ok(transcript) = transcript else {
            return self.start_fallback(ctrl).await;
        };
        if self.answered && super::policy::caller_finished(&transcript) {
            return self.goodbye(ctrl).await;
        }
        let published = self.published.clone();
        let (reply, end) =
            match published
                .profile
                .decide(&transcript, chrono::Utc::now(), self.clarified)
            {
                Decision::Route(id) => return self.dial(id, ctrl, ctx).await,
                Decision::Answer(answer) => (answer, PlaybackEnd::Answered),
                Decision::Clarify => {
                    self.clarified = true;
                    (
                        "Please say the name, extension, or department you want to reach.".into(),
                        PlaybackEnd::Listen,
                    )
                }
                Decision::Fallback => return self.start_fallback(ctrl).await,
            };
        drop(transcript);
        let audio = tokio::select! {
            _ = media.cancelled() => return Ok(AppAction::Exit),
            result = self.runtime.speech.synthesize(&published.profile.voice_id, &reply) => result,
        };
        match audio {
            Ok(audio) => self.play(&audio, end, ctrl).await,
            Err(_) => self.start_fallback(ctrl).await,
        }
    }
}

fn hangup() -> AppAction {
    AppAction::Hangup {
        reason: None,
        code: None,
    }
}

#[async_trait]
impl CallApp for ReceptionCall {
    fn name(&self) -> &str {
        ID
    }
    fn app_type(&self) -> CallAppType {
        CallAppType::Custom
    }

    async fn on_enter(
        &mut self,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> Result<AppAction> {
        self.extensions = Some(ctx.session_extensions.clone());
        if !self.published.profile.enabled || self.published.greeting.is_empty() {
            return Ok(AppAction::Hangup {
                reason: None,
                code: Some(480),
            });
        }
        self.media = ctx
            .session_extensions
            .read()
            .get::<ApplicationMedia>()
            .cloned();
        ctrl.answer().await?;
        self.listener = self.runtime.listeners.clone().try_acquire_owned().ok();
        if self.listener.is_none() {
            return self.start_fallback(ctrl).await;
        }
        let published = self.published.clone();
        self.play(&published.greeting, PlaybackEnd::Listen, ctrl)
            .await
    }

    async fn on_audio_complete(
        &mut self,
        track: String,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> Result<AppAction> {
        if let Some(queue) = &mut self.queue {
            let action = queue.on_audio_complete(track, ctrl, ctx).await;
            return self.queue_result(action, ctrl).await;
        }
        if self
            .playback
            .as_ref()
            .is_none_or(|playback| playback.track != track)
        {
            return Ok(AppAction::Continue);
        }
        ctrl.cancel_timeout(PLAYBACK_TIMEOUT);
        let end = self.playback.take().expect("matching playback").end;
        if end == PlaybackEnd::Hangup {
            return Ok(hangup());
        }
        if self.fallback {
            let id = self.published.profile.fallback_id.clone();
            if id.is_empty() {
                return Ok(hangup());
            }
            return self.dial(&id, ctrl, ctx).await;
        }
        if end == PlaybackEnd::Answered {
            self.answered = true;
            if self.turns >= MAX_TURNS {
                return self.goodbye(ctrl).await;
            }
            let published = self.published.clone();
            if let Some(action) = self
                .play_prompt(
                    &published.profile.conversation.follow_up,
                    &published.follow_up,
                    PlaybackEnd::Listen,
                    ctrl,
                )
                .await?
            {
                return Ok(action);
            }
        }
        self.interaction(ctrl, ctx).await
    }

    async fn on_external_event(
        &mut self,
        event: AppEvent,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> Result<AppAction> {
        if let Some(queue) = &mut self.queue {
            let action = queue.on_external_event(event, ctrl, ctx).await;
            return self.queue_result(action, ctrl).await;
        }
        Ok(AppAction::Continue)
    }

    async fn on_timeout(
        &mut self,
        id: String,
        ctrl: &mut CallController,
        ctx: &ApplicationContext,
    ) -> Result<AppAction> {
        if let Some(queue) = &mut self.queue {
            let action = queue.on_timeout(id, ctrl, ctx).await;
            return self.queue_result(action, ctrl).await;
        }
        if id == PLAYBACK_TIMEOUT {
            let _ = ctrl.stop_audio().await;
            if self
                .playback
                .take()
                .is_some_and(|playback| playback.end == PlaybackEnd::Hangup)
            {
                return Ok(hangup());
            }
            return self.start_fallback(ctrl).await;
        }
        Ok(AppAction::Continue)
    }

    async fn on_exit(&mut self, reason: ExitReason) -> Result<()> {
        self.playback.take();
        if let Some(mut queue) = self.queue.take() {
            queue.on_exit(reason).await?;
        }
        if let Some(extensions) = self.extensions.take() {
            extensions.write().remove::<LocalAgentTargets>();
        }
        Ok(())
    }
}
