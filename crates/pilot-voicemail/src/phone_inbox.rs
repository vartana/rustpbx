use std::{collections::BTreeMap, env, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::Path,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use constant_time_eq::constant_time_eq_32;
use rustpbx::{call::user::SipUser, console::ConsoleState};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{Runtime, VoicemailAddon, inbox, store::Mailbox};

// Optional JSON object keyed by extension. Generate a distinct random bearer
// token for each extension that should have native inbox access.
const GRANTS_ENV: &str = "RAYAHQ_PHONE_VOICEMAIL_GRANTS";
const EXTENSION_HEADER: &str = "x-rayahq-extension";

#[derive(Default)]
pub(super) struct Grants(Vec<(Mailbox, [u8; 32])>);

impl Grants {
    pub(super) fn from_env() -> Self {
        match env::var(GRANTS_ENV) {
            Ok(value) => match Self::parse(&value) {
                Some(grants) => grants,
                None => {
                    tracing::warn!(
                        "Invalid RayaHQ phone voicemail grants; phone access is disabled"
                    );
                    Self::default()
                }
            },
            Err(env::VarError::NotPresent) => Self::default(),
            Err(env::VarError::NotUnicode(_)) => {
                tracing::warn!("Invalid RayaHQ phone voicemail grants; phone access is disabled");
                Self::default()
            }
        }
    }

    fn parse(value: &str) -> Option<Self> {
        let config = serde_json::from_str::<BTreeMap<String, String>>(value).ok()?;
        let mut grants = Vec::with_capacity(config.len());
        for (extension, token) in config {
            let mailbox = Mailbox::from_key(&extension)?;
            if mailbox == Mailbox::Group || !valid_token(&token) {
                return None;
            }
            let fingerprint = fingerprint(&token);
            if grants
                .iter()
                .any(|(_, existing)| constant_time_eq_32(existing, &fingerprint))
            {
                return None;
            }
            grants.push((mailbox, fingerprint));
        }
        Some(Self(grants))
    }

    fn authenticate(&self, headers: &HeaderMap) -> Option<Mailbox> {
        let extension = single_header(headers, EXTENSION_HEADER)?;
        let authorization = single_header(headers, header::AUTHORIZATION.as_str())?;
        let (scheme, token) = authorization.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Bearer") || !valid_token(token) {
            return None;
        }
        let fingerprint = fingerprint(token);
        self.0
            .iter()
            .find(|(mailbox, existing)| {
                mailbox.key() == extension && constant_time_eq_32(existing, &fingerprint)
            })
            .map(|(mailbox, _)| *mailbox)
    }
}

fn valid_token(token: &str) -> bool {
    (32..=256).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn fingerprint(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

pub(super) fn api(addon: VoicemailAddon) -> Router<Arc<ConsoleState>> {
    Router::new()
        .route("/pilot-voicemail/phone", get(list))
        .route("/pilot-voicemail/phone/{mailbox}/messages/{id}", get(audio))
        .layer(axum::middleware::map_response(private_response))
        .layer(Extension(addon))
}

async fn private_response(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    if response.status() == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

/// Voicemail clients send the PBX account credentials over the same HTTPS
/// origin used for mailbox data. Existing bearer grants remain valid for
/// clients released before account-based access.
fn basic_credentials(headers: &HeaderMap) -> Option<(Mailbox, String)> {
    let extension = single_header(headers, EXTENSION_HEADER)?;
    let mailbox = Mailbox::from_key(extension)?;
    if mailbox == Mailbox::Group {
        return None;
    }
    let authorization = single_header(headers, header::AUTHORIZATION.as_str())?;
    let (scheme, encoded) = authorization.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Basic") || encoded.len() > 1024 {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
    let (username, password) = decoded.split_once(':')?;
    if username != extension || password.is_empty() || password.len() > 512 {
        return None;
    }
    Some((mailbox, password.to_owned()))
}

fn matches_sip_account(user: &SipUser, mailbox: Mailbox, password: &str) -> bool {
    user.enabled
        && user.username == mailbox.key()
        && user.password.as_deref().is_some_and(|expected| {
            !expected.is_empty()
                && constant_time_eq_32(&fingerprint(expected), &fingerprint(password))
        })
}

async fn authorize(
    addon: &VoicemailAddon,
    headers: &HeaderMap,
) -> Result<(Arc<Runtime>, Mailbox), StatusCode> {
    let runtime = addon.current().ok_or(StatusCode::UNAUTHORIZED)?;
    if let Some(mailbox) = runtime.phone_grants.authenticate(headers) {
        return Ok((runtime, mailbox));
    }

    let (mailbox, password) = basic_credentials(headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let server = runtime.server.upgrade().ok_or(StatusCode::UNAUTHORIZED)?;
    let user = server
        .user_backend
        .get_user(mailbox.key(), None, None)
        .await
        .ok()
        .flatten()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !matches_sip_account(&user, mailbox, &password) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok((runtime, mailbox))
}

fn can_read(account: Mailbox, target: Mailbox) -> bool {
    target.members().contains(&account.key())
}

async fn list(
    Extension(addon): Extension<VoicemailAddon>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let (runtime, account) = authorize(&addon, &headers).await?;
    let server = runtime.server.upgrade();
    let mut mailboxes = Vec::new();
    for mailbox in Mailbox::ALL
        .into_iter()
        .filter(|mailbox| can_read(account, *mailbox))
    {
        let messages = runtime.store.messages(mailbox).await.map_err(|_| {
            tracing::warn!("Could not list phone voicemail");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        mailboxes.push(json!({
            "key": mailbox.key(),
            "title": mailbox.title(),
            "display_name": inbox::mailbox_display_name(server.as_deref(), mailbox).await,
            "settings": {"enabled": runtime.store.settings(mailbox).await.enabled},
            "messages": messages,
        }));
    }
    Ok(Json(json!({ "mailboxes": mailboxes })).into_response())
}

async fn audio(
    Extension(addon): Extension<VoicemailAddon>,
    headers: HeaderMap,
    Path((key, id)): Path<(String, Uuid)>,
) -> Result<Response, StatusCode> {
    let (runtime, account) = authorize(&addon, &headers).await?;
    let mailbox = Mailbox::from_key(&key)
        .filter(|mailbox| can_read(account, *mailbox))
        .ok_or(StatusCode::NOT_FOUND)?;
    inbox::wav_response(runtime.store.message(mailbox, id)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::{path::PathBuf, sync::Weak};

    #[test]
    fn sip_password_is_bound_to_the_enabled_mailbox_owner() {
        let mut headers = HeaderMap::new();
        headers.insert(EXTENSION_HEADER, HeaderValue::from_static("9901"));
        let encoded = STANDARD.encode("9901:example:password");
        headers.insert(
            header::AUTHORIZATION,
            format!("Basic {encoded}").parse().unwrap(),
        );
        let (mailbox, password) = basic_credentials(&headers).unwrap();
        assert_eq!(mailbox, Mailbox::One);
        let mut user = SipUser {
            username: "9901".into(),
            enabled: true,
            password: Some("example:password".into()),
            ..Default::default()
        };
        assert!(matches_sip_account(&user, mailbox, &password));
        assert!(!matches_sip_account(&user, mailbox, "wrong"));
        assert!(!matches_sip_account(&user, Mailbox::Two, &password));
        user.enabled = false;
        assert!(!matches_sip_account(&user, mailbox, &password));
        headers.insert(EXTENSION_HEADER, HeaderValue::from_static("9902"));
        assert!(basic_credentials(&headers).is_none());
    }

    const ONE_TOKEN: &str = "first-test-only-account-token-1234567890";
    const TWO_TOKEN: &str = "second-test-only-account-token-0987654321";

    fn grants() -> Grants {
        Grants::parse(&json!({"9901": ONE_TOKEN, "9902": TWO_TOKEN}).to_string()).unwrap()
    }

    fn headers(extension: &'static str, token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(EXTENSION_HEADER, HeaderValue::from_static(extension));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    #[test]
    fn grants_require_matching_account_and_bearer() {
        let grants = grants();
        assert_eq!(
            grants.authenticate(&headers("9901", ONE_TOKEN)),
            Some(Mailbox::One)
        );
        assert_eq!(grants.authenticate(&headers("9902", ONE_TOKEN)), None);
        assert_eq!(grants.authenticate(&headers("9901", "wrong")), None);
        assert_eq!(grants.authenticate(&HeaderMap::new()), None);
        assert_eq!(
            Grants::default().authenticate(&headers("9901", ONE_TOKEN)),
            None
        );
        let mut duplicated = headers("9901", ONE_TOKEN);
        duplicated.append(EXTENSION_HEADER, HeaderValue::from_static("9901"));
        assert_eq!(grants.authenticate(&duplicated), None);
    }

    #[test]
    fn grants_reject_unknown_accounts_weak_tokens_and_shared_tokens() {
        for invalid in [
            json!({"9903": ONE_TOKEN}),
            json!({"group": ONE_TOKEN}),
            json!({"9901": "short"}),
            json!({"9901": ONE_TOKEN, "9902": ONE_TOKEN}),
        ] {
            assert!(Grants::parse(&invalid.to_string()).is_none());
        }
        assert!(Grants::parse("{").is_none());
    }

    struct TempRoot(PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn phone_inbox_scopes_both_listing_and_audio() {
        let root = TempRoot(env::temp_dir().join(format!("pilot-phone-test-{}", Uuid::new_v4())));
        let store = Arc::new(crate::Store::open(root.0.clone()).await.unwrap());
        let id = Uuid::new_v4();
        // Copy the bundled greeting to serve as synthetic WAV content.
        for mailbox in Mailbox::ALL {
            tokio::fs::write(
                store.message(mailbox, id),
                include_bytes!("../assets/default-greeting.wav"),
            )
            .await
            .unwrap();
        }
        let addon = VoicemailAddon::default();
        *addon.runtime.write().unwrap() = Some(Arc::new(Runtime {
            store,
            options: crate::Options {
                storage_dir: root.0.clone(),
                group_extension: "9899".into(),
                group_inbound: None,
            },
            server: Weak::new(),
            greeting: String::new(),
            phone_grants: grants(),
        }));
        for (extension, token, other) in [("9901", ONE_TOKEN, "9902"), ("9902", TWO_TOKEN, "9901")]
        {
            let credentials = headers(extension, token);
            let result = list(Extension(addon.clone()), credentials.clone())
                .await
                .unwrap();
            let body = to_bytes(result.into_body(), 64 * 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let mailboxes = body["mailboxes"].as_array().unwrap();
            assert_eq!(mailboxes.len(), 2);
            assert_eq!(mailboxes[0]["key"], extension);
            assert_eq!(mailboxes[0]["messages"][0]["id"], id.to_string());
            assert_eq!(mailboxes[1]["key"], "group");
            let denied = audio(
                Extension(addon.clone()),
                credentials.clone(),
                Path((other.into(), id)),
            )
            .await
            .unwrap_err();
            assert_eq!(denied, StatusCode::NOT_FOUND);
            for mailbox in [extension, "group"] {
                let allowed = audio(
                    Extension(addon.clone()),
                    credentials.clone(),
                    Path((mailbox.into(), id)),
                )
                .await
                .unwrap();
                assert_eq!(allowed.headers()[header::CONTENT_TYPE], "audio/wav");
            }
        }
        let mismatched = list(Extension(addon), headers("9901", TWO_TOKEN))
            .await
            .unwrap_err();
        assert_eq!(mismatched, StatusCode::UNAUTHORIZED);
    }
}
