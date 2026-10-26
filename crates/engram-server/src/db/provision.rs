//! Accounts on login, and the first admin (design §8.4, R-AUTH-7, threat model T34b).
//!
//! `bootstrap_admins` creates the **first** admin and nothing else. The rule applies only
//! while no user has role `admin` (any status), only to a spec never used before
//! (`bootstrap_used`), and only under a transaction-level advisory lock, so two first logins
//! at the same moment serialize and exactly one becomes admin. Once an admin exists, an
//! identity that happens to match a spec (a GitHub login renamed and re-registered by
//! someone else, a reassigned mailbox) is `pending` like anyone else.

use deadpool_postgres::Transaction;
use serde_json::json;

use crate::auth::{Role, UserStatus};
use crate::config::{BootstrapSpec, Provisioning};
use crate::db::audit::{self, Origin, action};

/// `pg_advisory_xact_lock` key for provisioning: "engram" + 2.
pub const PROVISION_LOCK_KEY: i64 = 0x656e_6772_616d_0002;

/// What a provider says about the person who just signed in. The key is
/// (`provider`, `issuer`, `subject`); everything else is profile data, refreshed each login.
#[derive(Debug, Clone)]
pub struct Identity {
    /// `github` or `oidc:<id>`.
    pub provider: String,
    pub issuer: String,
    /// OIDC `sub`, or the GitHub numeric id.
    pub subject: String,
    pub login: Option<String>,
    pub email: Option<String>,
    pub email_verified: bool,
    pub display_name: Option<String>,
    /// GitHub organizations the user is an active member of (only the configured ones are
    /// checked).
    pub active_orgs: Vec<String>,
}

impl Identity {
    /// `github:<login>` or `oidc:<id>:<email or sub>`: what the laptop shows as "signed in as".
    #[must_use]
    pub fn label(&self) -> String {
        let who = self
            .login
            .as_deref()
            .or(self.email.as_deref())
            .unwrap_or(&self.subject);
        format!("{}:{who}", self.provider)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Account {
    pub id: i64,
    pub role: Role,
    pub status: UserStatus,
    /// True when this login made the account the first admin.
    pub bootstrapped: bool,
    /// True when an auto-approve rule activated a pending account at this login.
    pub auto_approved: bool,
}

fn spec_matches(spec: &BootstrapSpec, id: &Identity) -> bool {
    match spec {
        BootstrapSpec::GithubId(n) => id.provider == "github" && &id.subject == n,
        BootstrapSpec::GithubLogin(l) => {
            id.provider == "github"
                && id
                    .login
                    .as_deref()
                    .is_some_and(|x| x.eq_ignore_ascii_case(l))
        }
        BootstrapSpec::OidcSub { id: pid, sub } => {
            id.provider == format!("oidc:{pid}") && &id.subject == sub
        }
        BootstrapSpec::OidcEmail { id: pid, email } => {
            id.provider == format!("oidc:{pid}")
                && id.email_verified
                && id
                    .email
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(email))
        }
    }
}

fn auto_approves(p: &Provisioning, id: &Identity) -> bool {
    if id.provider == "github" {
        return id.active_orgs.iter().any(|o| {
            p.auto_approve_github_orgs
                .iter()
                .any(|a| a.eq_ignore_ascii_case(o))
        });
    }
    id.email_verified
        && id
            .email
            .as_deref()
            .and_then(|e| e.rsplit_once('@'))
            .is_some_and(|(_, domain)| {
                p.auto_approve_email_domains
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(domain))
            })
}

/// Find or create the account for `id`, refresh its profile, and apply the bootstrap and
/// auto-approve rules to a pending account. Runs inside the caller's transaction (the login
/// transaction, which also creates the session and writes `login_success`).
pub async fn provision(
    tx: &Transaction<'_>,
    id: &Identity,
    p: &Provisioning,
    now: i64,
    origin: &Origin,
) -> Result<Account, tokio_postgres::Error> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&PROVISION_LOCK_KEY])
        .await?;
    let existing = tx
        .query_opt(
            "SELECT id, role, status FROM users WHERE provider = $1 AND issuer = $2 AND subject = $3 FOR UPDATE",
            &[&id.provider, &id.issuer, &id.subject],
        )
        .await?;
    let (user_id, mut role, mut status) = if let Some(row) = existing {
        let uid: i64 = row.get(0);
        tx.execute(
            "UPDATE users SET login = $2, email = $3, email_verified = $4, display_name = $5, last_login_at = $6
              WHERE id = $1",
            &[&uid, &id.login, &id.email, &id.email_verified, &id.display_name, &now],
        )
        .await?;
        (uid, parse_role(row.get(1)), parse_status(row.get(2)))
    } else {
        let row = tx
            .query_one(
                "INSERT INTO users (provider, issuer, subject, login, email, email_verified, display_name,
                                    role, status, created_at, last_login_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 'member', 'pending', $8, $8) RETURNING id",
                &[
                    &id.provider,
                    &id.issuer,
                    &id.subject,
                    &id.login,
                    &id.email,
                    &id.email_verified,
                    &id.display_name,
                    &now,
                ],
            )
            .await?;
        (row.get(0), Role::Member, UserStatus::Pending)
    };
    let mut account = Account {
        id: user_id,
        role,
        status,
        bootstrapped: false,
        auto_approved: false,
    };
    if status != UserStatus::Pending {
        return Ok(account);
    }

    let admin_exists: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM users WHERE role = 'admin')",
            &[],
        )
        .await?
        .get(0);
    if !admin_exists {
        for spec in p.bootstrap_admins.iter().filter(|s| spec_matches(s, id)) {
            let text = spec.as_spec();
            let used: bool = tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM bootstrap_used WHERE spec = $1)",
                    &[&text],
                )
                .await?
                .get(0);
            if used {
                continue;
            }
            tx.execute(
                "UPDATE users SET role = 'admin', status = 'active' WHERE id = $1",
                &[&user_id],
            )
            .await?;
            tx.execute(
                "INSERT INTO bootstrap_used (spec, user_id, at) VALUES ($1, $2, $3)",
                &[&text, &user_id, &now],
            )
            .await?;
            audit::write(
                tx,
                &audit::Entry {
                    at: now,
                    actor: Some(user_id),
                    action: action::BOOTSTRAP_ADMIN,
                    target_type: Some("user"),
                    target_id: Some(user_id.to_string()),
                    origin,
                    detail: json!({ "spec": text }),
                },
            )
            .await?;
            role = Role::Admin;
            status = UserStatus::Active;
            account.bootstrapped = true;
            break;
        }
    }
    if status == UserStatus::Pending && auto_approves(p, id) {
        role = p.auto_approve_role;
        status = UserStatus::Active;
        tx.execute(
            "UPDATE users SET role = $2, status = 'active' WHERE id = $1",
            &[&user_id, &role.as_str()],
        )
        .await?;
        account.auto_approved = true;
    }
    account.role = role;
    account.status = status;
    Ok(account)
}

/// The start-up warning while bootstrap specs remain configured and an admin exists. Lists
/// the specs by form only, never their values.
pub async fn bootstrap_warning<C: deadpool_postgres::GenericClient + Sync>(
    c: &C,
    p: &Provisioning,
) -> Result<Option<String>, tokio_postgres::Error> {
    if p.bootstrap_admins.is_empty() {
        return Ok(None);
    }
    let admin_exists: bool = c
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM users WHERE role = 'admin')",
            &[],
        )
        .await?
        .get(0);
    if !admin_exists {
        return Ok(None);
    }
    let forms: Vec<String> = p.bootstrap_admins.iter().map(BootstrapSpec::form).collect();
    Ok(Some(format!(
        "bootstrap_admins is ignored once an admin exists; remove it from server.toml ({})",
        forms.join(", ")
    )))
}

/// Columns are constrained by `CHECK`, so anything else is a corrupted row; treat it as the
/// least privilege.
#[must_use]
pub fn parse_role(s: &str) -> Role {
    s.parse().unwrap_or(Role::Viewer)
}

#[must_use]
pub fn parse_status(s: &str) -> UserStatus {
    s.parse().unwrap_or(UserStatus::Disabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gh(id: &str, login: &str) -> Identity {
        Identity {
            provider: "github".into(),
            issuer: "https://github.com".into(),
            subject: id.into(),
            login: Some(login.into()),
            email: None,
            email_verified: false,
            display_name: None,
            active_orgs: vec![],
        }
    }

    #[test]
    fn specs_match_their_own_identity_kind_only() {
        assert!(spec_matches(
            &BootstrapSpec::GithubId("42".into()),
            &gh("42", "x")
        ));
        assert!(!spec_matches(
            &BootstrapSpec::GithubId("42".into()),
            &gh("43", "x")
        ));
        assert!(spec_matches(
            &BootstrapSpec::GithubLogin("Alice".into()),
            &gh("1", "alice")
        ));
        let mut o = gh("sub-1", "x");
        o.provider = "oidc:okta".into();
        o.email = Some("a@corp.example".into());
        let sub = BootstrapSpec::OidcSub {
            id: "okta".into(),
            sub: "sub-1".into(),
        };
        assert!(spec_matches(&sub, &o));
        assert!(!spec_matches(&BootstrapSpec::GithubId("sub-1".into()), &o));
        let email = BootstrapSpec::OidcEmail {
            id: "okta".into(),
            email: "a@corp.example".into(),
        };
        assert!(!spec_matches(&email, &o), "unverified email never matches");
        o.email_verified = true;
        assert!(spec_matches(&email, &o));
    }

    #[test]
    fn auto_approve_needs_a_verified_domain_or_an_active_org() {
        let p = Provisioning {
            bootstrap_admins: vec![],
            auto_approve_email_domains: vec!["corp.example".into()],
            auto_approve_github_orgs: vec!["acme".into()],
            auto_approve_role: Role::Member,
        };
        let mut o = gh("s", "x");
        o.provider = "oidc:okta".into();
        o.email = Some("a@corp.example".into());
        assert!(!auto_approves(&p, &o));
        o.email_verified = true;
        assert!(auto_approves(&p, &o));
        o.email = Some("a@corp.example.evil".into());
        assert!(!auto_approves(&p, &o));
        let mut g = gh("1", "x");
        assert!(!auto_approves(&p, &g));
        g.active_orgs = vec!["ACME".into()];
        assert!(auto_approves(&p, &g));
    }
}
