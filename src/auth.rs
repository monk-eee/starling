use std::{collections::BTreeMap, env, fmt};

use anyhow::{Result, bail, ensure};
use clap::Args;
use http::HeaderValue;
use serde::Deserialize;
use url::Url;

const MAX_ENV_NAME_BYTES: usize = 128;
const MAX_TOKEN_BYTES: usize = 16 * 1024;
const RESERVED_ENV_PREFIXES: [&str; 2] = ["STARLING_FLOCK_", "OTEL_"];

/// Redacted wrapper around a validated `Authorization: Bearer <token>` header value.
/// Never implements `Display`, `Serialize`, or `Deserialize`.
#[derive(Clone)]
pub struct BearerToken {
    header_value: HeaderValue,
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl BearerToken {
    pub fn from_raw(var_name: &str, raw: &str) -> Result<Self> {
        ensure!(
            !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_graphic()),
            "target authentication environment variable {var_name} must be a non-empty bearer token without whitespace or control characters"
        );
        ensure!(
            raw.len() <= MAX_TOKEN_BYTES,
            "target authentication environment variable {var_name} exceeds maximum bearer token length"
        );
        let mut header_value = HeaderValue::from_str(&format!("Bearer {raw}")).map_err(|_| {
            anyhow::anyhow!("target authentication environment variable {var_name} is invalid")
        })?;
        header_value.set_sensitive(true);
        Ok(Self { header_value })
    }

    pub fn header_value(&self) -> HeaderValue {
        self.header_value.clone()
    }
}

/// Declarative credential reference bound to one exact HTTPS origin and named endpoint.
/// Never carries literal secrets or arbitrary headers.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetAuth {
    pub bearer_env: String,
    pub origin: String,
    #[serde(default)]
    pub endpoint: Option<String>,
}

impl TargetAuth {
    pub fn validate_for(
        &mut self,
        selected_endpoint_name: &str,
        selected_url: &Url,
        endpoints: &BTreeMap<String, Url>,
    ) -> Result<()> {
        validate_env_name(&self.bearer_env)?;
        self.origin = validate_https_origin(&self.origin)?;
        ensure!(
            selected_url.scheme() == "https",
            "target authentication requires an HTTPS endpoint; plaintext http:// is forbidden"
        );
        let target_origin = selected_url.origin().ascii_serialization();
        ensure!(
            target_origin == self.origin,
            "target auth origin {} does not match selected endpoint origin {target_origin}",
            self.origin
        );
        if let Some(bound) = &self.endpoint {
            ensure!(
                bound == "default" || endpoints.contains_key(bound),
                "target auth endpoint must be default or a name listed in target.endpoints"
            );
            ensure!(
                bound == selected_endpoint_name,
                "target auth is bound to endpoint '{bound}' and cannot be reused for endpoint '{selected_endpoint_name}'"
            );
        }
        Ok(())
    }
}

/// Resolved runtime credential bound to one exact canonical HTTPS origin.
/// Never serialized or deserialized.
#[derive(Clone)]
pub struct ResolvedAuth {
    origin: String,
    token: BearerToken,
}

impl fmt::Debug for ResolvedAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedAuth")
            .field("origin", &self.origin)
            .field("token", &self.token)
            .finish()
    }
}

impl ResolvedAuth {
    pub fn resolve(auth: &TargetAuth) -> Result<Self> {
        validate_env_name(&auth.bearer_env)?;
        let origin = validate_https_origin(&auth.origin)?;
        let Some(raw_os) = env::var_os(&auth.bearer_env) else {
            bail!(
                "target authentication environment variable {} is not set",
                auth.bearer_env
            );
        };
        let Ok(raw) = raw_os.into_string() else {
            bail!(
                "target authentication environment variable {} is not valid UTF-8",
                auth.bearer_env
            );
        };
        let token = BearerToken::from_raw(&auth.bearer_env, &raw)?;
        Ok(Self { origin, token })
    }

    pub fn header_for(&self, endpoint: &Url) -> Option<HeaderValue> {
        (endpoint.scheme() == "https" && endpoint.origin().ascii_serialization() == self.origin)
            .then(|| self.token.header_value())
    }
}

/// CLI options for binding a bearer-token environment variable to one exact HTTPS origin.
#[derive(Clone, Debug, Default, Args)]
pub struct AuthOptions {
    /// Environment variable holding a bearer token for an HTTPS MCP target.
    #[arg(long = "bearer-env", value_name = "VAR", requires = "auth_origin")]
    pub bearer_env: Option<String>,
    /// Exact HTTPS origin (https://host[:port]) bound to --bearer-env.
    #[arg(long = "auth-origin", value_name = "ORIGIN", requires = "bearer_env")]
    pub auth_origin: Option<String>,
}

impl AuthOptions {
    pub fn is_set(&self) -> bool {
        self.bearer_env.is_some() || self.auth_origin.is_some()
    }

    pub fn to_target_auth(&self, endpoint_name: String) -> Result<Option<TargetAuth>> {
        match (&self.bearer_env, &self.auth_origin) {
            (None, None) => Ok(None),
            (Some(bearer_env), Some(origin)) => Ok(Some(TargetAuth {
                bearer_env: bearer_env.clone(),
                origin: origin.clone(),
                endpoint: Some(endpoint_name),
            })),
            _ => bail!("provide both --bearer-env and --auth-origin together"),
        }
    }
}

pub fn validate_env_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    let valid_syntax = !bytes.is_empty()
        && bytes.len() <= MAX_ENV_NAME_BYTES
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    // Never echo the rejected value: a caller might have mistakenly pasted a literal token.
    ensure!(
        valid_syntax,
        "target.auth.bearer_env must be an environment variable name matching ^[A-Z_][A-Z0-9_]*$ (not a literal token)"
    );
    ensure!(
        !RESERVED_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix)),
        "target.auth.bearer_env must not reuse STARLING_FLOCK_* or OTEL_* environment variables"
    );
    Ok(())
}

pub fn validate_https_origin(raw: &str) -> Result<String> {
    const INVALID: &str = "target.auth.origin must be an exact HTTPS origin (https://host[:port]) without credentials, path, query, or fragment";
    // Never echo raw input: a caller might have pasted credentials or query tokens into the origin.
    ensure!(
        !raw.is_empty()
            && !raw.contains(['@', '?', '#', '\\'])
            && !raw.chars().any(|c| c.is_whitespace() || c.is_control()),
        INVALID
    );
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!(INVALID))?;
    ensure!(
        url.scheme() == "https",
        "target authentication requires an HTTPS origin; plaintext http:// is forbidden"
    );
    ensure!(
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && raw
                .split_once("://")
                .is_some_and(|(_, rest)| !rest.contains('/')),
        INVALID
    );
    Ok(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests;
