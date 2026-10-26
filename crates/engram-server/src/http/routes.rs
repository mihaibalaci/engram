//! The route table (design §7.3, §7.5, R-SRV-4).
//!
//! Every route the server answers is one [`RouteSpec`] in [`ROUTES`], and [`build_router`]
//! is the only place routes are registered: it iterates the table and wraps each handler
//! in the guard built from that spec's `auth`, `min_role` and `csrf`. The guard therefore
//! comes from the table, not from the handler, and a handler cannot be reached without it.
//! The team-UI and console routes of the next phase are already in the table and already
//! guarded; their handlers answer 501 until they are implemented.
//!
//! The authorization-matrix rows ([`MATRIX`]) list, for each route, the status every kind
//! of principal must get. The inventory test fails when a route has no row. Rows marked
//! `pending` belong to routes whose handlers come in the next phase (FEAT-004 removes the
//! marker when it adds `tests/authz_matrix.rs`, which runs every row against a server).

use std::collections::BTreeMap;

use axum::Router;
use axum::http::Method;
use axum::middleware::from_fn_with_state;
use axum::routing::{MethodFilter, MethodRouter, on};

use super::{ApiError, AppState, device_api, guard, middleware, pages, sync_api};
use crate::auth::Role;

/// How a route authenticates its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Public,
    /// `Authorization: Bearer engd_…`; never a cookie.
    Device,
    /// An active user's session.
    Session,
    /// A session whose user may still be pending.
    SessionAllowPending,
}

/// Who calls a route, which decides the Host check and how a missing session is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// Laptops and probes: no Host check (a laptop on the server host uses 127.0.0.1 while
    /// browsers use `public_url`), no cookies.
    Machine,
    /// Browser JSON and assets: Host must equal the `public_url` authority.
    Browser,
    /// A browser page: as `Browser`, and a missing session redirects to `/login`, a pending
    /// one to `/pending`.
    Page,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteId {
    Healthz,
    LoginPage,
    PendingPage,
    Asset,
    GithubStart,
    GithubCallback,
    OidcStart,
    OidcCallback,
    Logout,
    DeviceAuthorize,
    DeviceToken,
    SyncPush,
    SyncStatus,
    DeviceRevokeSelf,
    SpaShell,
    DevicePage,
    UiMe,
    UiTimeline,
    UiIntent,
    UiRiskyFiles,
    UiFilters,
    UiMyDevices,
    UiMyDeviceRevoke,
    UiDeviceDescribe,
    UiDeviceDecision,
    /// A console route of the next phase.
    Console,
}

#[derive(Debug, Clone)]
pub struct RouteSpec {
    pub method: Method,
    pub path: &'static str,
    pub auth: Auth,
    pub min_role: Option<Role>,
    pub csrf: bool,
    pub surface: Surface,
    pub id: RouteId,
}

const fn r(
    method: Method,
    path: &'static str,
    auth: Auth,
    min_role: Option<Role>,
    csrf: bool,
    surface: Surface,
    id: RouteId,
) -> RouteSpec {
    RouteSpec {
        method,
        path,
        auth,
        min_role,
        csrf,
        surface,
        id,
    }
}

use Auth::{Device, Public, Session, SessionAllowPending};
use Surface::{Browser, Machine, Page};

const GET: Method = Method::GET;
const POST: Method = Method::POST;
const ADMIN: Option<Role> = Some(Role::Admin);
const MEMBER: Option<Role> = Some(Role::Member);
const VIEWER: Option<Role> = Some(Role::Viewer);

/// Every route, in design §7.5 order.
pub static ROUTES: &[RouteSpec] = &[
    r(
        GET,
        "/healthz",
        Public,
        None,
        false,
        Machine,
        RouteId::Healthz,
    ),
    r(
        GET,
        "/login",
        Public,
        None,
        false,
        Browser,
        RouteId::LoginPage,
    ),
    r(
        GET,
        "/pending",
        Public,
        None,
        false,
        Browser,
        RouteId::PendingPage,
    ),
    r(
        GET,
        "/ui/{file}",
        Public,
        None,
        false,
        Browser,
        RouteId::Asset,
    ),
    r(
        GET,
        "/auth/github/start",
        Public,
        None,
        false,
        Browser,
        RouteId::GithubStart,
    ),
    r(
        GET,
        "/auth/oidc/{id}/start",
        Public,
        None,
        false,
        Browser,
        RouteId::OidcStart,
    ),
    r(
        GET,
        "/auth/github/callback",
        Public,
        None,
        false,
        Browser,
        RouteId::GithubCallback,
    ),
    r(
        GET,
        "/auth/oidc/{id}/callback",
        Public,
        None,
        false,
        Browser,
        RouteId::OidcCallback,
    ),
    r(
        POST,
        "/auth/logout",
        SessionAllowPending,
        None,
        true,
        Browser,
        RouteId::Logout,
    ),
    r(
        POST,
        "/api/v1/device/authorize",
        Public,
        None,
        false,
        Machine,
        RouteId::DeviceAuthorize,
    ),
    r(
        POST,
        "/api/v1/device/token",
        Public,
        None,
        false,
        Machine,
        RouteId::DeviceToken,
    ),
    r(
        POST,
        "/api/v1/sync/push",
        Device,
        MEMBER,
        false,
        Machine,
        RouteId::SyncPush,
    ),
    r(
        GET,
        "/api/v1/sync/status",
        Device,
        MEMBER,
        false,
        Machine,
        RouteId::SyncStatus,
    ),
    r(
        POST,
        "/api/v1/device/revoke-self",
        Device,
        None,
        false,
        Machine,
        RouteId::DeviceRevokeSelf,
    ),
    r(GET, "/", Session, VIEWER, false, Page, RouteId::SpaShell),
    r(
        GET,
        "/device",
        Session,
        VIEWER,
        false,
        Page,
        RouteId::DevicePage,
    ),
    r(
        GET,
        "/api/v1/ui/me",
        SessionAllowPending,
        None,
        false,
        Browser,
        RouteId::UiMe,
    ),
    r(
        GET,
        "/api/v1/ui/timeline",
        Session,
        VIEWER,
        false,
        Browser,
        RouteId::UiTimeline,
    ),
    r(
        GET,
        "/api/v1/ui/intents/{id}",
        Session,
        VIEWER,
        false,
        Browser,
        RouteId::UiIntent,
    ),
    r(
        GET,
        "/api/v1/ui/risky-files",
        Session,
        VIEWER,
        false,
        Browser,
        RouteId::UiRiskyFiles,
    ),
    r(
        GET,
        "/api/v1/ui/filters",
        Session,
        VIEWER,
        false,
        Browser,
        RouteId::UiFilters,
    ),
    r(
        GET,
        "/api/v1/ui/my/devices",
        Session,
        VIEWER,
        false,
        Browser,
        RouteId::UiMyDevices,
    ),
    r(
        POST,
        "/api/v1/ui/my/devices/{id}/revoke",
        Session,
        VIEWER,
        true,
        Browser,
        RouteId::UiMyDeviceRevoke,
    ),
    r(
        GET,
        "/api/v1/ui/device/{user_code}",
        Session,
        MEMBER,
        false,
        Browser,
        RouteId::UiDeviceDescribe,
    ),
    r(
        POST,
        "/api/v1/ui/device/decision",
        Session,
        MEMBER,
        true,
        Browser,
        RouteId::UiDeviceDecision,
    ),
    r(
        GET,
        "/api/v1/console/activity",
        Session,
        ADMIN,
        false,
        Browser,
        RouteId::Console,
    ),
    r(
        GET,
        "/api/v1/console/users",
        Session,
        ADMIN,
        false,
        Browser,
        RouteId::Console,
    ),
    r(
        GET,
        "/api/v1/console/users/{id}",
        Session,
        ADMIN,
        false,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/users/{id}/approve",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/users/{id}/role",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/users/{id}/disable",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/users/{id}/enable",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/devices/{id}/revoke",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        GET,
        "/api/v1/console/teams",
        Session,
        ADMIN,
        false,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/teams",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/teams/{id}/rename",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/teams/{id}/delete",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/teams/{id}/members",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/teams/{id}/members/{uid}/remove",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        GET,
        "/api/v1/console/repos",
        Session,
        ADMIN,
        false,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/repos/{id}/disable",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        POST,
        "/api/v1/console/repos/{id}/enable",
        Session,
        ADMIN,
        true,
        Browser,
        RouteId::Console,
    ),
    r(
        GET,
        "/api/v1/console/audit",
        Session,
        ADMIN,
        false,
        Browser,
        RouteId::Console,
    ),
];

async fn not_implemented() -> ApiError {
    ApiError::NotImplemented
}

fn endpoint(filter: MethodFilter, id: RouteId) -> MethodRouter<AppState> {
    match id {
        RouteId::Healthz => on(filter, pages::healthz),
        RouteId::LoginPage => on(filter, pages::login_page),
        RouteId::PendingPage => on(filter, pages::pending_page),
        RouteId::Asset => on(filter, pages::asset),
        RouteId::GithubStart => on(filter, pages::github_start),
        RouteId::GithubCallback => on(filter, pages::github_callback),
        RouteId::OidcStart => on(filter, pages::oidc_start),
        RouteId::OidcCallback => on(filter, pages::oidc_callback),
        RouteId::Logout => on(filter, pages::logout),
        RouteId::DeviceAuthorize => on(filter, device_api::authorize),
        RouteId::DeviceToken => on(filter, device_api::token),
        RouteId::SyncPush => on(filter, sync_api::push),
        RouteId::SyncStatus => on(filter, device_api::sync_status),
        RouteId::DeviceRevokeSelf => on(filter, device_api::revoke_self),
        RouteId::DevicePage => on(filter, pages::device_page),
        RouteId::UiMe => on(filter, pages::me),
        RouteId::UiDeviceDescribe => on(filter, device_api::describe),
        RouteId::UiDeviceDecision => on(filter, device_api::decision),
        RouteId::SpaShell
        | RouteId::UiTimeline
        | RouteId::UiIntent
        | RouteId::UiRiskyFiles
        | RouteId::UiFilters
        | RouteId::UiMyDevices
        | RouteId::UiMyDeviceRevoke
        | RouteId::Console => on(filter, not_implemented),
    }
}

fn filter_of(m: &Method) -> MethodFilter {
    if *m == Method::POST {
        MethodFilter::POST
    } else {
        MethodFilter::GET
    }
}

/// The router: every [`ROUTES`] entry behind its guard, then the global middleware.
pub fn build_router(state: AppState) -> Router {
    let mut by_path: BTreeMap<&'static str, MethodRouter<AppState>> = BTreeMap::new();
    for spec in ROUTES {
        let guarded = endpoint(filter_of(&spec.method), spec.id)
            .route_layer(from_fn_with_state((state.clone(), spec), guard::guard));
        let merged = match by_path.remove(spec.path) {
            Some(existing) => existing.merge(guarded),
            None => guarded,
        };
        by_path.insert(spec.path, merged);
    }
    let mut router: Router<AppState> = Router::new();
    for (path, mr) in by_path {
        router = router.route(path, mr);
    }
    router
        .fallback(|| async { ApiError::NotFound })
        .layer(from_fn_with_state(state.clone(), middleware::body_limit))
        .layer(from_fn_with_state(
            state.clone(),
            middleware::security_headers,
        ))
        .layer(axum::middleware::from_fn(middleware::access_log))
        .with_state(state)
}

/// Principals of the authorization matrix (design §13.3 AC-28).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal {
    Admin,
    Member,
    Viewer,
    Pending,
    Disabled,
    NoSession,
    Device,
    RevokedDevice,
    ExpiredDevice,
    BadCsrf,
    ForeignOrigin,
}

pub const PRINCIPALS: &[Principal] = &[
    Principal::Admin,
    Principal::Member,
    Principal::Viewer,
    Principal::Pending,
    Principal::Disabled,
    Principal::NoSession,
    Principal::Device,
    Principal::RevokedDevice,
    Principal::ExpiredDevice,
    Principal::BadCsrf,
    Principal::ForeignOrigin,
];

/// What a principal must get from a route. `Handler` means "past the guard": the status is
/// the handler's own (for example 400 on an empty body), never 401/403.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    Status(u16),
    Handler,
}

/// One route's row: the status each principal must get, in [`PRINCIPALS`] order, and whether
/// its handler is still to come.
#[derive(Debug, Clone)]
pub struct MatrixRow {
    pub method: Method,
    pub path: &'static str,
    pub expect: [Expect; 11],
    /// The handler is a later phase's; the row's statuses are the guard's.
    pub pending: bool,
}

const H: Expect = Expect::Handler;
const fn s(code: u16) -> Expect {
    Expect::Status(code)
}

// Principal order: admin, member, viewer, pending, disabled, no session, device, revoked
// device, expired device, bad CSRF (an admin session), foreign Origin (an admin session).
const PUBLIC: [Expect; 11] = [H; 11];
/// Device routes for members: sessions mean nothing to them, so every browser principal is 401.
const DEVICE_MEMBER: [Expect; 11] = [
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    H,
    s(401),
    s(401),
    s(401),
    s(401),
];
const SESSION_GET_VIEWER: [Expect; 11] = [
    H,
    H,
    H,
    s(403),
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    H,
    H,
];
const SESSION_GET_MEMBER: [Expect; 11] = [
    H,
    H,
    s(403),
    s(403),
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    H,
    H,
];
const SESSION_GET_ADMIN: [Expect; 11] = [
    H,
    s(403),
    s(403),
    s(403),
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    H,
    H,
];
const SESSION_POST_VIEWER: [Expect; 11] = [
    H,
    H,
    H,
    s(403),
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    s(403),
    s(403),
];
const SESSION_POST_MEMBER: [Expect; 11] = [
    H,
    H,
    s(403),
    s(403),
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    s(403),
    s(403),
];
const SESSION_POST_ADMIN: [Expect; 11] = [
    H,
    s(403),
    s(403),
    s(403),
    s(401),
    s(401),
    s(401),
    s(401),
    s(401),
    s(403),
    s(403),
];
/// Pages: no session → 302 /login; pending → 302 /pending.
const PAGE_VIEWER: [Expect; 11] = [
    H,
    H,
    H,
    s(302),
    s(302),
    s(302),
    s(302),
    s(302),
    s(302),
    H,
    H,
];

const fn row(method: Method, path: &'static str, expect: [Expect; 11], pending: bool) -> MatrixRow {
    MatrixRow {
        method,
        path,
        expect,
        pending,
    }
}

pub static MATRIX: &[MatrixRow] = &[
    row(GET, "/healthz", PUBLIC, false),
    row(GET, "/login", PUBLIC, false),
    row(GET, "/pending", PUBLIC, false),
    row(GET, "/ui/{file}", PUBLIC, false),
    row(GET, "/auth/github/start", PUBLIC, false),
    row(GET, "/auth/oidc/{id}/start", PUBLIC, false),
    row(GET, "/auth/github/callback", PUBLIC, false),
    row(GET, "/auth/oidc/{id}/callback", PUBLIC, false),
    // Logout allows pending users and answers 401 to a disabled one (the session is deleted).
    row(
        POST,
        "/auth/logout",
        [
            H,
            H,
            H,
            H,
            s(401),
            s(401),
            s(401),
            s(401),
            s(401),
            s(403),
            s(403),
        ],
        false,
    ),
    row(POST, "/api/v1/device/authorize", PUBLIC, false),
    row(POST, "/api/v1/device/token", PUBLIC, false),
    row(POST, "/api/v1/sync/push", DEVICE_MEMBER, false),
    row(GET, "/api/v1/sync/status", DEVICE_MEMBER, false),
    row(POST, "/api/v1/device/revoke-self", DEVICE_MEMBER, false),
    row(GET, "/", PAGE_VIEWER, true),
    row(GET, "/device", PAGE_VIEWER, false),
    row(
        GET,
        "/api/v1/ui/me",
        [H, H, H, H, s(401), s(401), s(401), s(401), s(401), H, H],
        false,
    ),
    row(GET, "/api/v1/ui/timeline", SESSION_GET_VIEWER, true),
    row(GET, "/api/v1/ui/intents/{id}", SESSION_GET_VIEWER, true),
    row(GET, "/api/v1/ui/risky-files", SESSION_GET_VIEWER, true),
    row(GET, "/api/v1/ui/filters", SESSION_GET_VIEWER, true),
    row(GET, "/api/v1/ui/my/devices", SESSION_GET_VIEWER, true),
    row(
        POST,
        "/api/v1/ui/my/devices/{id}/revoke",
        SESSION_POST_VIEWER,
        true,
    ),
    row(
        GET,
        "/api/v1/ui/device/{user_code}",
        SESSION_GET_MEMBER,
        false,
    ),
    row(
        POST,
        "/api/v1/ui/device/decision",
        SESSION_POST_MEMBER,
        false,
    ),
    row(GET, "/api/v1/console/activity", SESSION_GET_ADMIN, true),
    row(GET, "/api/v1/console/users", SESSION_GET_ADMIN, true),
    row(GET, "/api/v1/console/users/{id}", SESSION_GET_ADMIN, true),
    row(
        POST,
        "/api/v1/console/users/{id}/approve",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/users/{id}/role",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/users/{id}/disable",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/users/{id}/enable",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/devices/{id}/revoke",
        SESSION_POST_ADMIN,
        true,
    ),
    row(GET, "/api/v1/console/teams", SESSION_GET_ADMIN, true),
    row(POST, "/api/v1/console/teams", SESSION_POST_ADMIN, true),
    row(
        POST,
        "/api/v1/console/teams/{id}/rename",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/teams/{id}/delete",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/teams/{id}/members",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/teams/{id}/members/{uid}/remove",
        SESSION_POST_ADMIN,
        true,
    ),
    row(GET, "/api/v1/console/repos", SESSION_GET_ADMIN, true),
    row(
        POST,
        "/api/v1/console/repos/{id}/disable",
        SESSION_POST_ADMIN,
        true,
    ),
    row(
        POST,
        "/api/v1/console/repos/{id}/enable",
        SESSION_POST_ADMIN,
        true,
    ),
    row(GET, "/api/v1/console/audit", SESSION_GET_ADMIN, true),
];

/// The matrix row of a route.
#[must_use]
pub fn matrix_row(method: &Method, path: &str) -> Option<&'static MatrixRow> {
    MATRIX
        .iter()
        .find(|r| r.method == *method && r.path == path)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use engram_wire::{Ack, AckStatus, EventKind, PushResponse, SyncStatusResponse};

    use super::*;

    #[test]
    fn every_route_has_an_authorization_matrix_row_and_no_row_is_stale() {
        let mut seen = HashSet::new();
        for spec in ROUTES {
            assert!(
                seen.insert((spec.method.clone(), spec.path)),
                "route listed twice: {} {}",
                spec.method,
                spec.path
            );
            assert!(
                matrix_row(&spec.method, spec.path).is_some(),
                "route {} {} has no authorization-matrix row",
                spec.method,
                spec.path
            );
        }
        for row in MATRIX {
            assert!(
                ROUTES
                    .iter()
                    .any(|s| s.method == row.method && s.path == row.path),
                "matrix row {} {} has no route",
                row.method,
                row.path
            );
        }
        assert_eq!(MATRIX.len(), ROUTES.len());
    }

    #[test]
    fn matrix_rows_agree_with_the_specs() {
        for spec in ROUTES {
            let row = matrix_row(&spec.method, spec.path).unwrap();
            let at = |p: Principal| row.expect[PRINCIPALS.iter().position(|x| *x == p).unwrap()];
            match spec.auth {
                Auth::Public => assert!(
                    row.expect.iter().all(|e| *e == Expect::Handler),
                    "{}",
                    spec.path
                ),
                Auth::Device => {
                    assert_eq!(at(Principal::Device), Expect::Handler, "{}", spec.path);
                    assert_eq!(
                        at(Principal::RevokedDevice),
                        Expect::Status(401),
                        "{}",
                        spec.path
                    );
                    assert_eq!(
                        at(Principal::NoSession),
                        Expect::Status(401),
                        "{}",
                        spec.path
                    );
                }
                Auth::Session | Auth::SessionAllowPending => {
                    assert_ne!(
                        at(Principal::Device),
                        Expect::Handler,
                        "{}: a device token is not a session",
                        spec.path
                    );
                    assert_ne!(at(Principal::Disabled), Expect::Handler, "{}", spec.path);
                    assert_ne!(at(Principal::NoSession), Expect::Handler, "{}", spec.path);
                    if spec.min_role == Some(Role::Admin) {
                        assert_eq!(at(Principal::Viewer), Expect::Status(403), "{}", spec.path);
                        assert_eq!(at(Principal::Member), Expect::Status(403), "{}", spec.path);
                    }
                    if spec.csrf {
                        assert_eq!(at(Principal::BadCsrf), Expect::Status(403), "{}", spec.path);
                        assert_eq!(
                            at(Principal::ForeignOrigin),
                            Expect::Status(403),
                            "{}",
                            spec.path
                        );
                    }
                }
            }
            if spec.method == Method::POST
                && matches!(spec.auth, Auth::Session | Auth::SessionAllowPending)
            {
                assert!(
                    spec.csrf,
                    "state-changing browser route {} without CSRF",
                    spec.path
                );
            }
        }
    }

    #[test]
    fn this_phase_marks_exactly_the_next_phases_routes_pending() {
        for spec in ROUTES {
            let row = matrix_row(&spec.method, spec.path).unwrap();
            let later = matches!(
                spec.id,
                RouteId::SpaShell
                    | RouteId::UiTimeline
                    | RouteId::UiIntent
                    | RouteId::UiRiskyFiles
                    | RouteId::UiFilters
                    | RouteId::UiMyDevices
                    | RouteId::UiMyDeviceRevoke
                    | RouteId::Console
            );
            assert_eq!(row.pending, later, "{} {}", spec.method, spec.path);
        }
    }

    /// The device API answers only acks, retry hints, status and error bodies (AC-37): no
    /// response type can carry an instruction to a laptop.
    #[test]
    fn device_api_responses_are_only_acks_status_and_errors() {
        let keys = |v: serde_json::Value| -> Vec<String> {
            v.as_object().unwrap().keys().cloned().collect()
        };
        let push = PushResponse {
            acks: vec![Ack {
                kind: EventKind::Intent,
                id: "x".into(),
                status: AckStatus::Rejected,
                reason: Some("r".into()),
            }],
            retry_after_secs: Some(1),
        };
        let v = serde_json::to_value(&push).unwrap();
        assert_eq!(keys(v.clone()), ["acks", "retry_after_secs"]);
        let ack_keys = keys(v["acks"][0].clone());
        assert_eq!(ack_keys, ["id", "kind", "reason", "status"]);
        let st = SyncStatusResponse {
            device_id: "1".into(),
            device_name: "n".into(),
            identity: "i".into(),
        };
        assert_eq!(
            keys(serde_json::to_value(st).unwrap()),
            ["device_id", "device_name", "identity"]
        );
        let device_routes: Vec<_> = ROUTES
            .iter()
            .filter(|s| s.auth == Auth::Device)
            .map(|s| s.id)
            .collect();
        assert_eq!(
            device_routes,
            [
                RouteId::SyncPush,
                RouteId::SyncStatus,
                RouteId::DeviceRevokeSelf
            ]
        );
        assert!(
            ROUTES
                .iter()
                .all(|s| s.method == Method::GET || s.method == Method::POST)
        );
    }
}
