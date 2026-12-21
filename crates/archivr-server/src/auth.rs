use anyhow::Result;
use argon2::password_hash::{SaltString, rand_core::OsRng};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::{extract::FromRequestParts, http::request::Parts};
use axum_extra::extract::CookieJar;
use rand::RngCore;

use crate::routes::{ApiError, AppState};
use archivr_core::{auth_credentials, database};

/// Minimum seconds between `api_tokens.last_used_at` writes for one token.
const TOKEN_TOUCH_INTERVAL_SECS: i64 = 60;

// Role bit constants
pub const ROLE_GUEST: u32 = 1; // bit 0
pub const ROLE_USER: u32 = 2; // bit 1
pub const ROLE_ADMIN: u32 = 4; // bit 2
pub const ROLE_OWNER: u32 = 8; // bit 3

#[derive(Clone, Debug)]
pub enum AuthUser {
    Guest,
    Authenticated { user_id: i64, role_bits: u32 },
}

impl AuthUser {
    pub fn require_auth(&self) -> Result<(i64, u32), ApiError> {
        match self {
            AuthUser::Authenticated { user_id, role_bits } => Ok((*user_id, *role_bits)),
            AuthUser::Guest => Err(ApiError::unauthorized("login required")),
        }
    }

    pub fn require_role(&self, bit: u32) -> Result<(), ApiError> {
        match self {
            AuthUser::Authenticated { role_bits, .. } if role_bits & bit != 0 => Ok(()),
            AuthUser::Authenticated { .. } => Err(ApiError::forbidden("insufficient permissions")),
            AuthUser::Guest => Err(ApiError::unauthorized("login required")),
        }
    }

    pub fn has_role(&self, bit: u32) -> bool {
        matches!(self, AuthUser::Authenticated { role_bits, .. } if role_bits & bit != 0)
    }
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, std::convert::Infallible> {
        let jar = CookieJar::from_headers(&parts.headers);
        let session_uid = jar.get("session").map(|cookie| cookie.value().to_owned());
        let token_hash = parts
            .headers
            .get("Authorization")
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.strip_prefix("Bearer "))
            .map(hash_token);
        if session_uid.is_none() && token_hash.is_none() {
            return Ok(AuthUser::Guest);
        }
        let user = state
            .databases
            .auth(state.auth_db_path.as_ref().clone(), move |conn| {
                // Preserve session-cookie precedence, falling back to Bearer credentials.
                if let Some(session_uid) = session_uid
                    && let Ok(Some(session)) = database::get_session(conn, &session_uid)
                {
                    let should_touch = chrono::DateTime::parse_from_rfc3339(&session.last_seen_at)
                        .map(|last| {
                            chrono::Utc::now() - last.with_timezone(&chrono::Utc)
                                > chrono::Duration::seconds(60)
                        })
                        .unwrap_or(true);
                    if should_touch {
                        let _ = database::touch_session(conn, &session_uid);
                    }
                    return Ok(AuthUser::Authenticated {
                        user_id: session.user_id,
                        role_bits: session.role_bits,
                    });
                }
                if let Some(token_hash) = token_hash
                    && let Ok(Some((user_id, token_uid))) =
                        database::get_user_for_token(conn, &token_hash)
                    && let Ok(role_bits) = database::compute_role_bits(conn, user_id)
                {
                    let _ = auth_credentials::touch_token_throttled(
                        conn,
                        &token_uid,
                        TOKEN_TOUCH_INTERVAL_SECS,
                    );
                    return Ok(AuthUser::Authenticated { user_id, role_bits });
                }
                Ok(AuthUser::Guest)
            })
            .await
            .unwrap_or(AuthUser::Guest);
        Ok(user)
    }
}

// Password helpers

pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("password hashing failed: {e}"))?
        .to_string();
    Ok(hash)
}

pub fn verify_password(password: &str, hash: &str) -> Result<bool> {
    let parsed =
        PasswordHash::new(hash).map_err(|e| anyhow::anyhow!("invalid password hash: {e}"))?;
    Ok(Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok())
}

// Token helpers

pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
}

pub fn hash_token(raw: &str) -> String {
    archivr_core::hash::hash_bytes(raw.as_bytes())
}
