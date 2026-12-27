//! The "Private data" page: create, unlock, add, import and remove private values. Values go in and never come out.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use ibos_vault::{KdfParams, Vault, VaultError};
use serde_json::{Map, Value, json};

use crate::App;
use crate::routes::{Api, ApiError};

const LOCK_AFTER: Duration = Duration::from_mins(15);
const MIN_PASSPHRASE: usize = 10;

#[derive(Debug)]
pub(crate) struct Private {
    path: Option<PathBuf>,
    open: Mutex<Option<(Vault, Instant)>>,
}

impl Private {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self { path, open: Mutex::new(None) }
    }

    fn path(&self) -> Result<&PathBuf, ApiError> {
        self.path.as_ref().ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "private data is not enabled"))
    }

    /// Run `f` on the unlocked vault; locks it first if it has been idle too long.
    fn with<T>(&self, f: impl FnOnce(&mut Vault) -> Result<T, VaultError>) -> Result<T, ApiError> {
        let mut g = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if g.as_ref().is_some_and(|(_, t)| t.elapsed() > LOCK_AFTER) {
            *g = None;
        }
        let Some((v, used)) = g.as_mut() else {
            return Err(ApiError::new(StatusCode::UNAUTHORIZED, "locked: enter your passphrase"));
        };
        *used = Instant::now();
        f(v).map_err(|e| ApiError::invalid(e.to_string()))
    }
}

pub(crate) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/private/state", get(state))
        .route("/api/private/unlock", post(unlock))
        .route("/api/private/lock", post(lock))
        .route("/api/private/set", post(set))
        .route("/api/private/import", post(import))
        .route("/api/private/remove", post(remove))
}

fn body(bytes: &Bytes) -> Result<Map<String, Value>, ApiError> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(ApiError::invalid("expected a JSON object")),
    }
}

fn sites(m: &Map<String, Value>) -> Vec<String> {
    m.get("sites")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
}

async fn state(State(app): State<Arc<App>>) -> Api {
    let p = app.private.path()?;
    let exists = Vault::exists(p);
    let labels = app.private.with(|v| Ok(v.labels())).ok();
    Ok(Json(json!({"exists": exists, "unlocked": labels.is_some(), "labels": labels.unwrap_or_default()})))
}

async fn unlock(State(app): State<Arc<App>>, bytes: Bytes) -> Api {
    let m = body(&bytes)?;
    let pass = m.get("passphrase").and_then(Value::as_str).unwrap_or_default().to_owned();
    let create = m.get("create").and_then(Value::as_bool).unwrap_or(false);
    let path = app.private.path()?.clone();
    // Argon2 is deliberately slow: keep it off the async threads
    let opened = tokio::task::spawn_blocking(move || {
        if create {
            if pass.chars().count() < MIN_PASSPHRASE {
                return Err(ApiError::invalid(format!(
                    "use at least {MIN_PASSPHRASE} characters: the passphrase is the only key"
                )));
            }
            Vault::create(&path, &pass, KdfParams::interactive()).map_err(|e| ApiError::invalid(e.to_string()))
        } else {
            Vault::open(&path, &pass).map_err(|e| match e {
                VaultError::Unlock => ApiError::new(StatusCode::UNAUTHORIZED, "wrong passphrase"),
                other => ApiError::invalid(other.to_string()),
            })
        }
    })
    .await
    .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))??;
    *app.private.open.lock().unwrap_or_else(PoisonError::into_inner) = Some((opened, Instant::now()));
    Ok(Json(json!({"ok": true})))
}

async fn lock(State(app): State<Arc<App>>) -> Api {
    app.private.path()?;
    *app.private.open.lock().unwrap_or_else(PoisonError::into_inner) = None;
    Ok(Json(json!({"ok": true})))
}

async fn set(State(app): State<Arc<App>>, bytes: Bytes) -> Api {
    let m = body(&bytes)?;
    app.private.path()?;
    let label = m.get("label").and_then(Value::as_str).unwrap_or_default().to_owned();
    let value = m.get("value").and_then(Value::as_str).unwrap_or_default().to_owned();
    let sensitive = m.get("sensitive").and_then(Value::as_bool).unwrap_or(false) || ibos_vault::looks_sensitive(&label);
    let sites = sites(&m);
    app.private.with(|v| {
        let refs: Vec<&str> = sites.iter().map(String::as_str).collect();
        v.set(&label, &value, &refs, sensitive)?;
        v.save()
    })?;
    Ok(Json(json!({"ok": true})))
}

async fn import(State(app): State<Arc<App>>, bytes: Bytes) -> Api {
    let m = body(&bytes)?;
    app.private.path()?;
    let text = m.get("text").and_then(Value::as_str).unwrap_or_default().to_owned();
    let sites = sites(&m);
    let added = app.private.with(|v| {
        let refs: Vec<&str> = sites.iter().map(String::as_str).collect();
        let n = v.import(&text, &refs)?;
        v.save()?;
        Ok(n)
    })?;
    Ok(Json(json!({"added": added})))
}

async fn remove(State(app): State<Arc<App>>, bytes: Bytes) -> Api {
    let m = body(&bytes)?;
    app.private.path()?;
    let label = m.get("label").and_then(Value::as_str).unwrap_or_default().to_owned();
    let removed = app.private.with(|v| {
        let r = v.remove(&label);
        v.save()?;
        Ok(r)
    })?;
    Ok(Json(json!({"removed": removed})))
}
