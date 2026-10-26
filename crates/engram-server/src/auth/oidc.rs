//! Generic OpenID Connect login (design §8.2, R-AUTH-1, threat model T31–T34).
//!
//! Authorization code flow with PKCE `S256`, `state` and `nonce`, configured by discovery URL,
//! client id and secret only, so Okta, Entra ID, Google Workspace or Keycloak work by
//! configuration. The pieces this module adds around `openidconnect`:
//!
//! - **Discovery cache.** Metadata (with its JWKS) is cached for an hour. A token whose `kid`
//!   is not in the cached set triggers one JWKS refetch, at most once a minute per provider,
//!   so a key rotation at the IdP is picked up without letting a stream of bad tokens turn
//!   into a stream of fetches.
//! - **Algorithm allow-list.** The intersection of the provider's advertised
//!   `id_token_signing_alg_values_supported` and the asymmetric set {RS256/384/512,
//!   PS256/384/512, ES256, ES384, EdDSA}. `none` and every `HS*` are never accepted, and the
//!   verifier is built without the client secret, so no HMAC key exists to confuse with.
//! - **Claims the crate leaves to the caller.** `azp` must equal the client id when present
//!   or when `aud` has several entries, and `iat` may be at most 60 s ahead. `exp` is checked
//!   by the crate against "now − 60 s" (the leeway), using the injected clock.
//! - **RFC 9207.** An `iss` on the callback must equal the configured issuer (mix-up defence,
//!   together with the per-provider callback path and the flow row bound to its provider).

use std::sync::{Arc, Mutex};

use openidconnect::core::{
    CoreAuthenticationFlow, CoreClient, CoreClientAuthMethod, CoreIdTokenVerifier,
    CoreJsonWebKeySet, CoreJwsSigningAlgorithm, CoreProviderMetadata,
};
use openidconnect::{
    AuthType, AuthorizationCode, ClientId, ClientSecret, CsrfToken, IssuerUrl, Nonce,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
};

use super::LoginError;
use crate::clock::secs;
use crate::config::Oidc;
use crate::db::provision::Identity;

/// Metadata and JWKS are refetched after this.
pub const METADATA_TTL_SECS: i64 = 3_600;
/// At most one JWKS refetch per this, per provider, on an unknown `kid`.
pub const JWKS_REFETCH_SECS: i64 = 60;
/// `exp` and `iat` leeway.
pub const LEEWAY_SECS: i64 = 60;

const ALLOWED_ALGS: &[CoreJwsSigningAlgorithm] = &[
    CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
    CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha384,
    CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha512,
    CoreJwsSigningAlgorithm::RsaSsaPssSha256,
    CoreJwsSigningAlgorithm::RsaSsaPssSha384,
    CoreJwsSigningAlgorithm::RsaSsaPssSha512,
    CoreJwsSigningAlgorithm::EcdsaP256Sha256,
    CoreJwsSigningAlgorithm::EcdsaP384Sha384,
    CoreJwsSigningAlgorithm::EdDsa,
];

#[derive(Clone)]
struct Cached {
    metadata: Arc<CoreProviderMetadata>,
    fetched_at: i64,
}

/// One configured `[[oidc]]` provider.
pub struct OidcProvider {
    pub cfg: Oidc,
    cache: Mutex<Option<Cached>>,
    last_jwks_refetch: Mutex<Option<i64>>,
}

/// What the start of a login produces: the IdP URL to redirect to, and the values the flow
/// row keeps.
pub struct Start {
    pub url: String,
    pub nonce: String,
    pub pkce_verifier: String,
}

fn to_datetime(micros: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_micros(micros).unwrap_or_default()
}

impl OidcProvider {
    #[must_use]
    pub fn new(cfg: Oidc) -> Self {
        Self {
            cfg,
            cache: Mutex::new(None),
            last_jwks_refetch: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn provider_key(&self) -> String {
        format!("oidc:{}", self.cfg.id)
    }

    async fn metadata(
        &self,
        http: &reqwest::Client,
        now: i64,
    ) -> Result<Arc<CoreProviderMetadata>, LoginError> {
        if let Some(c) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            && now - c.fetched_at < secs(METADATA_TTL_SECS)
        {
            return Ok(c.metadata);
        }
        let issuer =
            IssuerUrl::new(self.cfg.issuer.clone()).map_err(|_| LoginError::ProviderUnavailable)?;
        let metadata = CoreProviderMetadata::discover_async(issuer, http).await.map_err(|e| {
            tracing::warn!(provider = %self.provider_key(), error = %e, "OIDC discovery failed");
            LoginError::ProviderUnavailable
        })?;
        let metadata = Arc::new(metadata);
        *self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Cached {
            metadata: metadata.clone(),
            fetched_at: now,
        });
        Ok(metadata)
    }

    /// Refetch the JWKS after an unknown `kid`, unless one was fetched in the last minute.
    async fn refetch_jwks(
        &self,
        http: &reqwest::Client,
        now: i64,
    ) -> Option<Arc<CoreProviderMetadata>> {
        {
            let mut last = self
                .last_jwks_refetch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.is_some_and(|t| now - t < secs(JWKS_REFETCH_SECS)) {
                return None;
            }
            *last = Some(now);
        }
        let current = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let jwks = match CoreJsonWebKeySet::fetch_async(current.metadata.jwks_uri(), http).await {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!(provider = %self.provider_key(), error = %e, "JWKS refetch failed");
                return None;
            }
        };
        let mut md = (*current.metadata).clone();
        md = md.set_jwks(jwks);
        let md = Arc::new(md);
        *self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Cached {
            metadata: md.clone(),
            fetched_at: current.fetched_at,
        });
        Some(md)
    }

    fn client(
        &self,
        md: &CoreProviderMetadata,
        redirect_uri: &str,
    ) -> Result<
        CoreClient<
            openidconnect::EndpointSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointMaybeSet,
            openidconnect::EndpointMaybeSet,
        >,
        LoginError,
    > {
        let auth_type = match md.token_endpoint_auth_methods_supported() {
            Some(m)
                if !m.contains(&CoreClientAuthMethod::ClientSecretBasic)
                    && m.contains(&CoreClientAuthMethod::ClientSecretPost) =>
            {
                AuthType::RequestBody
            }
            _ => AuthType::BasicAuth,
        };
        let redirect = RedirectUrl::new(redirect_uri.to_owned())
            .map_err(|_| LoginError::ProviderUnavailable)?;
        Ok(CoreClient::from_provider_metadata(
            md.clone(),
            ClientId::new(self.cfg.client_id.clone()),
            Some(ClientSecret::new(self.cfg.client_secret.expose().clone())),
        )
        .set_redirect_uri(redirect)
        .set_auth_type(auth_type))
    }

    /// Begin a login: the authorization URL with `state`, a fresh nonce and a PKCE challenge.
    pub async fn start(
        &self,
        http: &reqwest::Client,
        redirect_uri: &str,
        state: &str,
        now: i64,
    ) -> Result<Start, LoginError> {
        let md = self.metadata(http, now).await?;
        let client = self.client(&md, redirect_uri)?;
        let nonce = super::random_b64url32();
        let pkce_verifier = super::random_b64url32();
        let challenge = PkceCodeChallenge::from_code_verifier_sha256(&PkceCodeVerifier::new(
            pkce_verifier.clone(),
        ));
        let state_owned = state.to_owned();
        let nonce_owned = nonce.clone();
        let mut req = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                move || CsrfToken::new(state_owned),
                move || Nonce::new(nonce_owned),
            )
            .set_pkce_challenge(challenge);
        for s in self.cfg.scopes.iter().filter(|s| s.as_str() != "openid") {
            req = req.add_scope(Scope::new(s.clone()));
        }
        let (url, _, _) = req.url();
        Ok(Start {
            url: url.to_string(),
            nonce,
            pkce_verifier,
        })
    }

    /// Finish a login: exchange the code and validate the ID token.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish(
        &self,
        http: &reqwest::Client,
        redirect_uri: &str,
        code: &str,
        pkce_verifier: &str,
        nonce: &str,
        iss_param: Option<&str>,
        now: i64,
    ) -> Result<Identity, LoginError> {
        if let Some(iss) = iss_param
            && iss != self.cfg.issuer
        {
            return Err(LoginError::IssuerMismatch);
        }
        let md = self.metadata(http, now).await?;
        let client = self.client(&md, redirect_uri)?;
        let token = client
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .map_err(|_| LoginError::ProviderUnavailable)?
            .set_pkce_verifier(PkceCodeVerifier::new(pkce_verifier.to_owned()))
            .request_async(http)
            .await
            .map_err(|e| {
                tracing::warn!(provider = %self.provider_key(), error = %error_class(&e), "OIDC code exchange failed");
                LoginError::CodeExchange
            })?;
        let Some(id_token) = token.id_token() else {
            return Err(LoginError::TokenInvalid("no id_token"));
        };

        let nonce = Nonce::new(nonce.to_owned());
        let mut md = md;
        let mut refetched = false;
        loop {
            let allowed: Vec<CoreJwsSigningAlgorithm> = md
                .id_token_signing_alg_values_supported()
                .iter()
                .filter(|a| ALLOWED_ALGS.contains(a))
                .cloned()
                .collect();
            let issuer = IssuerUrl::new(self.cfg.issuer.clone())
                .map_err(|_| LoginError::ProviderUnavailable)?;
            let iat_limit = to_datetime(now + secs(LEEWAY_SECS));
            let verifier = CoreIdTokenVerifier::new_public_client(
                ClientId::new(self.cfg.client_id.clone()),
                issuer,
                md.jwks().clone(),
            )
            .set_allowed_algs(allowed)
            .set_time_fn(move || to_datetime(now - secs(LEEWAY_SECS)))
            .set_issue_time_verifier_fn(move |iat| {
                if iat <= iat_limit {
                    Ok(())
                } else {
                    Err("issued in the future".to_owned())
                }
            });
            match id_token.claims(&verifier, &nonce) {
                Ok(claims) => {
                    let aud = claims.audiences();
                    let azp_ok = match claims.authorized_party() {
                        Some(azp) => azp.as_str() == self.cfg.client_id,
                        None => aud.len() <= 1,
                    };
                    if !azp_ok {
                        return Err(LoginError::TokenInvalid("azp"));
                    }
                    return Ok(Identity {
                        provider: self.provider_key(),
                        issuer: claims.issuer().as_str().to_owned(),
                        subject: claims.subject().as_str().to_owned(),
                        login: claims.preferred_username().map(|u| u.as_str().to_owned()),
                        email: claims.email().map(|e| e.as_str().to_owned()),
                        email_verified: claims.email_verified().unwrap_or(false),
                        display_name: claims
                            .name()
                            .and_then(|n| n.get(None))
                            .map(|n| n.as_str().to_owned()),
                        active_orgs: Vec::new(),
                    });
                }
                Err(openidconnect::ClaimsVerificationError::SignatureVerification(
                    openidconnect::SignatureVerificationError::NoMatchingKey,
                )) if !refetched => {
                    refetched = true;
                    match self.refetch_jwks(http, now).await {
                        Some(new_md) => md = new_md,
                        None => return Err(LoginError::TokenInvalid("unknown signing key")),
                    }
                }
                Err(e) => {
                    tracing::warn!(provider = %self.provider_key(), check = %claim_error_class(&e), "ID token rejected");
                    return Err(LoginError::TokenInvalid(claim_error_class(&e)));
                }
            }
        }
    }
}

/// A short class for a claims failure; never the token or its values.
fn claim_error_class(e: &openidconnect::ClaimsVerificationError) -> &'static str {
    use openidconnect::ClaimsVerificationError as C;
    use openidconnect::SignatureVerificationError as S;
    match e {
        C::Expired(_) => "expired",
        C::InvalidAudience(_) => "audience",
        C::InvalidIssuer(_) => "issuer",
        C::InvalidNonce(_) => "nonce",
        C::SignatureVerification(S::DisallowedAlg(_) | S::UnsupportedAlg(_)) => "algorithm",
        C::SignatureVerification(S::NoSignature) => "unsigned",
        C::SignatureVerification(S::NoMatchingKey) => "unknown signing key",
        C::SignatureVerification(_) => "signature",
        _ => "claims",
    }
}

/// The class of a token-endpoint failure, without the response body.
fn error_class<E: std::error::Error>(
    e: &openidconnect::RequestTokenError<
        E,
        openidconnect::StandardErrorResponse<openidconnect::core::CoreErrorResponseType>,
    >,
) -> String {
    match e {
        openidconnect::RequestTokenError::ServerResponse(r) => {
            format!("server error {}", r.error())
        }
        openidconnect::RequestTokenError::Request(_) => "request failed".to_owned(),
        openidconnect::RequestTokenError::Parse(_, _) => "unreadable response".to_owned(),
        openidconnect::RequestTokenError::Other(_) => "other".to_owned(),
    }
}
