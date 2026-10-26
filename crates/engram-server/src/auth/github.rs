//! GitHub login (design §8.3, R-AUTH-2, threat model T34, T36).
//!
//! GitHub user login is OAuth2, not OIDC: there is no ID token, so identity comes from the
//! user API after the code exchange. The flow keeps the same protections as OIDC (`state`
//! bound to the login cookie, PKCE `S256`, a single-use flow row bound to this provider).
//!
//! - Identity key: (`github`, `oauth_base`, numeric `id`). The login is profile data, so a
//!   renamed account maps to the same user and a re-registered login does not.
//! - Org restriction: when `allowed_orgs` is set, `GET /user/memberships/orgs/{org}` must say
//!   `state = "active"` for at least one of them, at every login.
//! - The access token lives only inside [`GithubProvider::finish`]: it is never stored,
//!   logged or returned (`oauth2::AccessToken`'s `Debug` is redacted as well).

use oauth2::basic::BasicClient;
use oauth2::{
    AuthType, AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge,
    PkceCodeVerifier, RedirectUrl, Scope, TokenResponse, TokenUrl,
};
use serde::Deserialize;

use super::LoginError;
use crate::config::Github;
use crate::db::provision::Identity;

pub struct GithubProvider {
    pub cfg: Github,
}

pub struct Start {
    pub url: String,
    pub pkce_verifier: String,
}

#[derive(Deserialize)]
struct User {
    id: u64,
    login: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct Email {
    email: String,
    primary: bool,
    verified: bool,
}

#[derive(Deserialize)]
struct Membership {
    state: String,
}

fn base(u: &reqwest::Url) -> &str {
    u.as_str().trim_end_matches('/')
}

impl GithubProvider {
    #[must_use]
    pub const fn new(cfg: Github) -> Self {
        Self { cfg }
    }

    fn client(
        &self,
        redirect_uri: &str,
    ) -> Result<
        BasicClient<
            oauth2::EndpointSet,
            oauth2::EndpointNotSet,
            oauth2::EndpointNotSet,
            oauth2::EndpointNotSet,
            oauth2::EndpointSet,
        >,
        LoginError,
    > {
        let ob = base(&self.cfg.oauth_base);
        let auth = AuthUrl::new(format!("{ob}/login/oauth/authorize"))
            .map_err(|_| LoginError::ProviderUnavailable)?;
        let token = TokenUrl::new(format!("{ob}/login/oauth/access_token"))
            .map_err(|_| LoginError::ProviderUnavailable)?;
        let redirect = RedirectUrl::new(redirect_uri.to_owned())
            .map_err(|_| LoginError::ProviderUnavailable)?;
        Ok(BasicClient::new(ClientId::new(self.cfg.client_id.clone()))
            .set_client_secret(ClientSecret::new(self.cfg.client_secret.expose().clone()))
            .set_auth_uri(auth)
            .set_token_uri(token)
            .set_redirect_uri(redirect)
            // GitHub documents the client credentials as body parameters.
            .set_auth_type(AuthType::RequestBody))
    }

    /// The authorization URL. `read:org` is asked for only when an org is checked.
    pub fn start(
        &self,
        redirect_uri: &str,
        state: &str,
        check_orgs: bool,
    ) -> Result<Start, LoginError> {
        let pkce_verifier = super::random_b64url32();
        let challenge = PkceCodeChallenge::from_code_verifier_sha256(&PkceCodeVerifier::new(
            pkce_verifier.clone(),
        ));
        let state_owned = state.to_owned();
        let client = self.client(redirect_uri)?;
        let mut req = client
            .authorize_url(move || CsrfToken::new(state_owned))
            .add_scope(Scope::new("read:user".into()))
            .add_scope(Scope::new("user:email".into()))
            .set_pkce_challenge(challenge);
        if check_orgs {
            req = req.add_scope(Scope::new("read:org".into()));
        }
        let (url, _) = req.url();
        Ok(Start {
            url: url.to_string(),
            pkce_verifier,
        })
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        http: &reqwest::Client,
        token: &str,
        path: &str,
    ) -> Result<Option<T>, LoginError> {
        let url = format!("{}{path}", base(&self.cfg.api_base));
        let r = http
            .get(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header(
                reqwest::header::USER_AGENT,
                concat!("engram-server/", env!("CARGO_PKG_VERSION")),
            )
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|_| {
                tracing::warn!(path, "GitHub API unreachable");
                LoginError::ProviderUnavailable
            })?;
        match r.status().as_u16() {
            200 => r.json::<T>().await.map(Some).map_err(|_| {
                tracing::warn!(path, "GitHub API answer unreadable");
                LoginError::ProviderUnavailable
            }),
            403 | 404 => Ok(None),
            status => {
                tracing::warn!(path, status, "GitHub API refused");
                Err(LoginError::ProviderUnavailable)
            }
        }
    }

    /// Exchange the code, read the user, their primary verified email and the state of each
    /// org in `orgs`. Applies `allowed_orgs`.
    pub async fn finish(
        &self,
        http: &reqwest::Client,
        redirect_uri: &str,
        code: &str,
        pkce_verifier: &str,
        orgs: &[String],
    ) -> Result<Identity, LoginError> {
        let token = self
            .client(redirect_uri)?
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .set_pkce_verifier(PkceCodeVerifier::new(pkce_verifier.to_owned()))
            .request_async(http)
            .await
            .map_err(|e| {
                let class = match &e {
                    oauth2::RequestTokenError::ServerResponse(r) => r.error().to_string(),
                    oauth2::RequestTokenError::Request(_) => "request failed".to_owned(),
                    oauth2::RequestTokenError::Parse(_, _) => "unreadable response".to_owned(),
                    oauth2::RequestTokenError::Other(_) => "other".to_owned(),
                };
                tracing::warn!(provider = "github", error = %class, "GitHub code exchange failed");
                LoginError::CodeExchange
            })?;
        let access = token.access_token().secret();

        let user: User = self
            .get(http, access, "/user")
            .await?
            .ok_or(LoginError::ProviderUnavailable)?;
        let emails: Vec<Email> = self
            .get(http, access, "/user/emails")
            .await?
            .unwrap_or_default();
        let primary = emails.into_iter().find(|e| e.primary && e.verified);

        let mut active_orgs = Vec::new();
        for org in orgs {
            let m: Option<Membership> = self
                .get(http, access, &format!("/user/memberships/orgs/{org}"))
                .await?;
            if m.is_some_and(|m| m.state == "active") {
                active_orgs.push(org.clone());
            }
        }
        if !self.cfg.allowed_orgs.is_empty()
            && !self
                .cfg
                .allowed_orgs
                .iter()
                .any(|a| active_orgs.iter().any(|o| o.eq_ignore_ascii_case(a)))
        {
            return Err(LoginError::OrgNotAllowed);
        }
        Ok(Identity {
            provider: "github".to_owned(),
            issuer: self.cfg.issuer(),
            subject: user.id.to_string(),
            login: Some(user.login),
            email_verified: primary.is_some(),
            email: primary.map(|e| e.email),
            display_name: user.name,
            active_orgs,
        })
    }
}
