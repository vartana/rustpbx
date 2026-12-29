use anyhow::{Context, Result, ensure};
use rustpbx::media::wav_reader::WavReader;
use serde::{Deserialize, Serialize};
use std::{
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::RwLock,
};
use uuid::Uuid;

pub const SECONDS_PER_RING: u64 = 6;
pub const EXTENSIONS: [&str; 2] = ["9901", "9902"];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum Mailbox {
    #[serde(rename = "9901")]
    One,
    #[serde(rename = "9902")]
    Two,
    #[serde(rename = "group")]
    Group,
}

impl Mailbox {
    pub const ALL: [Self; 3] = [Self::One, Self::Two, Self::Group];

    pub fn key(self) -> &'static str {
        match self {
            Self::One => "9901",
            Self::Two => "9902",
            Self::Group => "group",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::One => "Extension 9901",
            Self::Two => "Extension 9902",
            Self::Group => "Shared call group",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mailbox| mailbox.key() == key)
    }

    pub fn members(self) -> &'static [&'static str] {
        match self {
            Self::One => &EXTENSIONS[..1],
            Self::Two => &EXTENSIONS[1..],
            Self::Group => &EXTENSIONS,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub enabled: bool,
    pub rings: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            rings: 4,
        }
    }
}

impl Settings {
    pub fn validate(self) -> Result<()> {
        ensure!((1..=10).contains(&self.rings), "rings must be from 1 to 10");
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct SettingsFile {
    #[serde(rename = "9901")]
    one: Settings,
    #[serde(rename = "9902")]
    two: Settings,
    group: Settings,
}

impl SettingsFile {
    fn select(&mut self, mailbox: Mailbox) -> &mut Settings {
        match mailbox {
            Mailbox::One => &mut self.one,
            Mailbox::Two => &mut self.two,
            Mailbox::Group => &mut self.group,
        }
    }
}

pub struct Store {
    root: PathBuf,
    settings: RwLock<SettingsFile>,
}

#[derive(Serialize)]
pub struct Message {
    pub id: Uuid,
    pub received_at: u64,
    #[serde(flatten)]
    metadata: MessageMetadata,
}

#[derive(Default, Deserialize, Serialize)]
struct MessageMetadata {
    caller: Option<String>,
    duration_seconds: Option<f64>,
}

impl Store {
    pub async fn open(root: PathBuf) -> Result<Self> {
        ensure!(
            root.is_absolute(),
            "voicemail storage path must be absolute"
        );
        for directory in
            std::iter::once(root.clone()).chain(Mailbox::ALL.map(|m| root.join(m.key())))
        {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&directory)?;
            ensure!(
                !fs::symlink_metadata(&directory).await?.is_symlink(),
                "voicemail directory cannot be a symlink"
            );
        }
        write_private(
            &root.join("greeting-lead-in.wav"),
            &crate::greeting::lead_in()?,
        )
        .await?;
        let settings = match fs::read(root.join("settings.json")).await {
            Ok(data) => {
                serde_json::from_slice::<SettingsFile>(&data).context("read voicemail settings")?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => SettingsFile::default(),
            Err(e) => return Err(e.into()),
        };
        for entry in [settings.one, settings.two, settings.group] {
            entry.validate()?;
        }
        Ok(Self {
            root,
            settings: RwLock::new(settings),
        })
    }

    pub async fn settings(&self, mailbox: Mailbox) -> Settings {
        let current = self.settings.read().await;
        match mailbox {
            Mailbox::One => current.one,
            Mailbox::Two => current.two,
            Mailbox::Group => current.group,
        }
    }

    pub async fn save(&self, mailbox: Mailbox, settings: Settings) -> Result<()> {
        settings.validate()?;
        let mut current = self.settings.write().await;
        let mut updated = current.clone();
        *updated.select(mailbox) = settings;
        let staged = self.root.join(format!(".settings-{}.tmp", Uuid::new_v4()));
        let destination = self.root.join("settings.json");
        let encoded = serde_json::to_vec_pretty(&updated)?;
        // Do disk I/O before releasing the settings lock so simultaneous saves
        // cannot lose another mailbox's changes. Synchronous here is bounded
        // to a small local file and prevents cancellation between rename and
        // publication to the running PBX.
        let result = (|| -> Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&staged)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            std::fs::rename(&staged, &destination)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
        result?;
        *current = updated;
        Ok(())
    }

    pub fn lead_in(&self) -> PathBuf {
        self.root.join("greeting-lead-in.wav")
    }

    pub fn greeting(&self, mailbox: Mailbox) -> PathBuf {
        self.root.join(mailbox.key()).join("greeting.wav")
    }

    pub async fn has_greeting(&self, mailbox: Mailbox) -> bool {
        fs::symlink_metadata(self.greeting(mailbox))
            .await
            .is_ok_and(|metadata| metadata.file_type().is_file())
    }

    pub async fn save_greeting(&self, mailbox: Mailbox, bytes: &[u8]) -> Result<()> {
        write_private(&self.greeting(mailbox), bytes).await
    }

    pub async fn save_default_greeting(&self, bytes: &[u8]) -> Result<()> {
        write_private(&self.root.join("default-greeting.wav"), bytes).await
    }

    pub async fn reset_greeting(&self, mailbox: Mailbox) -> Result<()> {
        match fs::remove_file(self.greeting(mailbox)).await {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            result => Ok(result?),
        }
    }

    pub fn pending(&self, mailbox: Mailbox, id: Uuid) -> PathBuf {
        self.root
            .join(mailbox.key())
            .join(format!(".{id}.pending.wav"))
    }

    pub fn message(&self, mailbox: Mailbox, id: Uuid) -> PathBuf {
        self.root.join(mailbox.key()).join(format!("{id}.wav"))
    }

    pub async fn publish(
        &self,
        mailbox: Mailbox,
        id: Uuid,
        caller: Option<String>,
        duration_seconds: f64,
    ) -> Result<()> {
        let pending = self.pending(mailbox, id);
        if completed_wav(&pending).await? {
            let message = self.message(mailbox, id);
            let sidecar = message.with_extension("json");
            let metadata = MessageMetadata {
                caller,
                duration_seconds: Some(duration_seconds),
            };
            // Publish the WAV last so the inbox never sees a half-written
            // recording. A metadata failure must not discard the audio.
            if let Err(error) = write_private(&sidecar, &serde_json::to_vec(&metadata)?).await {
                tracing::warn!(%id, %error, "Could not save voicemail metadata");
            }
            if let Err(error) = fs::rename(pending, message).await {
                let _ = fs::remove_file(sidecar).await;
                return Err(error.into());
            }
        } else {
            // Empty or interrupted recordings never appear in the inbox.
            fs::remove_file(pending).await?;
        }
        Ok(())
    }

    pub async fn delete_message(&self, mailbox: Mailbox, id: Uuid) -> std::io::Result<()> {
        let message = self.message(mailbox, id);
        remove_if_present(&message).await?;
        remove_if_present(&message.with_extension("json")).await
    }

    pub async fn messages(&self, mailbox: Mailbox) -> Result<Vec<Message>> {
        let mut entries = fs::read_dir(self.root.join(mailbox.key())).await?;
        let mut result = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|v| v.strip_suffix(".wav"))
                .and_then(|v| Uuid::parse_str(v).ok())
            else {
                continue;
            };
            if !entry.file_type().await?.is_file() {
                continue;
            }
            let file_metadata = match entry.metadata().await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let received_at = file_metadata
                .modified()?
                .duration_since(UNIX_EPOCH)?
                .as_secs();
            let path = entry.path();
            let metadata = match fs::read(path.with_extension("json")).await {
                Ok(bytes) => serde_json::from_slice(&bytes).ok(),
                Err(_) => None,
            };
            let metadata = match metadata {
                Some(metadata) => metadata,
                None => MessageMetadata {
                    caller: None,
                    duration_seconds: tokio::task::spawn_blocking(move || {
                        let wav = WavReader::open(path).ok()?;
                        let rate = wav.spec().sample_rate;
                        (rate > 0).then(|| f64::from(wav.duration()) / f64::from(rate))
                    })
                    .await?,
                },
            };
            result.push(Message {
                id,
                received_at,
                metadata,
            });
        }
        result.sort_by_key(|message| std::cmp::Reverse(message.received_at));
        Ok(result)
    }
}

async fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path).await {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

async fn write_private(destination: &Path, bytes: &[u8]) -> Result<()> {
    let staged = destination.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = async {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&staged)
            .await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        fs::rename(&staged, destination).await?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(staged).await;
    }
    result
}

async fn completed_wav(path: &Path) -> Result<bool> {
    let mut file = fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    if length <= 44 {
        return Ok(false);
    }
    let mut header = [0; 12];
    file.read_exact(&mut header).await?;
    let riff_length = u32::from_le_bytes(header[4..8].try_into().unwrap());
    Ok(&header[..4] == b"RIFF" && &header[8..] == b"WAVE" && u64::from(riff_length) + 8 == length)
}

pub async fn greeting_from_embedded(root: &Path, contents: &[u8]) -> Result<PathBuf> {
    let path = root.join("default-greeting.wav");
    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .await
    {
        Ok(mut file) => {
            file.write_all(contents).await?;
            file.sync_all().await?;
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    Ok(path)
}
