use crate::db;
use actix_web::{
    body::BoxBody,
    dev::{Service, ServiceRequest, ServiceResponse, Transform},
    web, Error, FromRequest, HttpMessage, HttpRequest,
};
use deadpool_postgres::Pool;
use futures_util::{
    future::{ready, LocalBoxFuture, Ready},
    FutureExt,
};
use opentelemetry::KeyValue;
use std::{
    collections::HashMap,
    rc::Rc,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

const AUTH_CACHE_TTL: Duration = Duration::from_secs(300);
const AUTH_CACHE_MAX_ENTRIES: usize = 10_000;
const AUTH_CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Hash, Eq, PartialEq)]
struct AuthenticationCacheKey {
    group_name: String,
    token_hash: String,
}

struct CachedAuthentication {
    group_id: i64,
    expires_at: Instant,
}

struct AuthenticationCacheInner {
    entries: HashMap<AuthenticationCacheKey, CachedAuthentication>,
    last_sweep: Instant,
}

pub struct AuthenticationCache {
    inner: RwLock<AuthenticationCacheInner>,
}

impl AuthenticationCache {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(AuthenticationCacheInner {
                entries: HashMap::new(),
                last_sweep: Instant::now(),
            }),
        }
    }

    pub fn entry_count(&self) -> usize {
        self.inner
            .read()
            .map(|inner| inner.entries.len())
            .unwrap_or(0)
    }

    fn get(&self, group_name: &str, token_hash: &str) -> Option<i64> {
        let inner = self.inner.read().ok()?;
        let key = AuthenticationCacheKey {
            group_name: group_name.to_owned(),
            token_hash: token_hash.to_owned(),
        };
        let group_id = inner
            .entries
            .get(&key)
            .filter(|entry| entry.expires_at > Instant::now())
            .map(|entry| entry.group_id);
        crate::telemetry::metrics().auth_cache_lookups.add(
            1,
            &[KeyValue::new(
                "result",
                if group_id.is_some() { "hit" } else { "miss" },
            )],
        );
        group_id
    }

    fn insert(&self, group_name: &str, token_hash: String, group_id: i64) {
        let Ok(mut inner) = self.inner.write() else {
            return;
        };
        let now = Instant::now();
        if now.duration_since(inner.last_sweep) >= AUTH_CACHE_SWEEP_INTERVAL {
            inner.entries.retain(|_, entry| entry.expires_at > now);
            inner.last_sweep = now;
        }
        if inner.entries.len() >= AUTH_CACHE_MAX_ENTRIES {
            return;
        }
        inner.entries.insert(
            AuthenticationCacheKey {
                group_name: group_name.to_owned(),
                token_hash,
            },
            CachedAuthentication {
                group_id,
                expires_at: now + AUTH_CACHE_TTL,
            },
        );
    }
}

impl Default for AuthenticationCache {
    fn default() -> Self {
        Self::new()
    }
}

pub struct AuthenticateMiddlewareFactory {
    cache: Arc<AuthenticationCache>,
}
impl AuthenticateMiddlewareFactory {
    pub fn new(cache: Arc<AuthenticationCache>) -> Self {
        AuthenticateMiddlewareFactory { cache }
    }
}
impl<S, B> Transform<S, ServiceRequest> for AuthenticateMiddlewareFactory
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
{
    type Response = ServiceResponse<BoxBody>;
    type Error = Error;
    type InitError = ();
    type Transform = AuthenticateMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(AuthenticateMiddleware {
            service: Rc::new(service),
            cache: Arc::clone(&self.cache),
        }))
    }
}

pub struct AuthenticationResult {
    pub group_id: i64,
}
type AuthenticationInfo = Rc<AuthenticationResult>;
pub struct Authenticated(AuthenticationInfo);
impl std::ops::Deref for Authenticated {
    type Target = AuthenticationInfo;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl FromRequest for Authenticated {
    type Error = Error;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _payload: &mut actix_web::dev::Payload) -> Self::Future {
        let value = req.extensions().get::<AuthenticationInfo>().cloned();
        let result = match value {
            Some(v) => Ok(Authenticated(v)),
            None => Err(actix_web::error::ErrorUnauthorized("")),
        };
        ready(result)
    }
}
pub struct AuthenticateMiddleware<S> {
    service: Rc<S>,
    cache: Arc<AuthenticationCache>,
}

/// Authenticate against the database on cache miss.
/// Returns Ok(group_id) on success, or an error response to return directly.
async fn authenticate_via_db(
    req: &ServiceRequest,
    group_name: &str,
    token: &str,
    token_hash: &str,
    cache: &AuthenticationCache,
) -> Result<i64, actix_web::Error> {
    let db_pool = req
        .app_data::<web::Data<Pool>>()
        .ok_or_else(|| actix_web::error::ErrorInternalServerError(""))?;
    let client = db_pool
        .get()
        .await
        .map_err(|_| actix_web::error::ErrorInternalServerError(""))?;

    // ApiError's status mapping answers a missing group with 401 and any
    // database failure with 500.
    let group_id = db::get_group(&client, group_name, token).await?;

    cache.insert(group_name, token_hash.to_owned(), group_id);
    Ok(group_id)
}

impl<S, B> Service<ServiceRequest> for AuthenticateMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: actix_web::body::MessageBody + 'static,
{
    type Response = ServiceResponse<BoxBody>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;
    fn poll_ready(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let srv = Rc::clone(&self.service);
        let cache = Arc::clone(&self.cache);

        async move {
            let group_name = match req.match_info().get("group_name") {
                Some(group_name) => group_name,
                None => {
                    return Ok(req.error_response(actix_web::error::ErrorBadRequest(
                        "Missing group name from request",
                    )));
                }
            };

            if group_name != "_" {
                let auth_header = match req.headers().get("Authorization") {
                    Some(auth_header) => auth_header,
                    None => {
                        return Ok(req.error_response(actix_web::error::ErrorBadRequest(
                            "Authorization header missing from request",
                        )));
                    }
                };
                let token = match auth_header.to_str() {
                    Ok(token) => token,
                    Err(_) => {
                        return Ok(req.error_response(actix_web::error::ErrorBadRequest(
                            "Unable to parse Authorization header",
                        )));
                    }
                };

                let token_hash = crate::crypto::token_hash(token, group_name);
                let group_id = match cache.get(group_name, &token_hash) {
                    Some(group_id) => group_id,
                    None => match authenticate_via_db(&req, group_name, token, &token_hash, &cache)
                        .await
                    {
                        Ok(group_id) => group_id,
                        Err(e) => return Ok(req.error_response(e)),
                    },
                };

                let authentication_result = AuthenticationResult { group_id };
                req.extensions_mut()
                    .insert::<AuthenticationInfo>(Rc::new(authentication_result));
            }

            let res = srv.call(req).await?;
            Ok(res.map_into_boxed_body())
        }
        .boxed_local()
    }
}

#[cfg(test)]
mod tests {
    use super::{AuthenticateMiddlewareFactory, Authenticated, AuthenticationCache};
    use actix_web::{http::StatusCode, test as atest, web, App, HttpResponse};
    use std::sync::Arc;

    async fn whoami(auth: Authenticated) -> HttpResponse {
        HttpResponse::Ok().body(auth.group_id.to_string())
    }

    async fn open() -> HttpResponse {
        HttpResponse::Ok().body("open")
    }

    /// Send `req` through the middleware. The app has no database pool, so a
    /// cache miss fails with 500.
    async fn call(
        cache: Arc<AuthenticationCache>,
        req: atest::TestRequest,
    ) -> (StatusCode, String) {
        let app = atest::init_service(
            App::new().service(
                web::scope("/api/group/{group_name}")
                    .wrap(AuthenticateMiddlewareFactory::new(cache))
                    .route("/whoami", web::get().to(whoami))
                    .route("/open", web::get().to(open)),
            ),
        )
        .await;
        let res = atest::call_service(&app, req.to_request()).await;
        let status = res.status();
        let body = atest::read_body(res).await;
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[actix_web::test]
    async fn cached_token_authenticates_request() {
        let cache = Arc::new(AuthenticationCache::new());
        cache.insert(
            "ironmen",
            crate::crypto::token_hash("secret-token", "ironmen"),
            42,
        );
        let req = atest::TestRequest::get()
            .uri("/api/group/ironmen/whoami")
            .insert_header(("Authorization", "secret-token"));
        assert_eq!(call(cache, req).await, (StatusCode::OK, "42".to_owned()));
    }

    #[actix_web::test]
    async fn missing_authorization_is_rejected() {
        let req = atest::TestRequest::get().uri("/api/group/ironmen/whoami");
        let (status, body) = call(Arc::new(AuthenticationCache::new()), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "Authorization header missing from request");
    }

    #[actix_web::test]
    async fn cache_miss_without_database_is_server_error() {
        let req = atest::TestRequest::get()
            .uri("/api/group/ironmen/whoami")
            .insert_header(("Authorization", "secret-token"));
        let (status, _) = call(Arc::new(AuthenticationCache::new()), req).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[actix_web::test]
    async fn placeholder_group_skips_authentication() {
        let cache = Arc::new(AuthenticationCache::new());
        let req = atest::TestRequest::get().uri("/api/group/_/open");
        assert_eq!(
            call(cache.clone(), req).await,
            (StatusCode::OK, "open".to_owned())
        );
        // ...but an endpoint that needs the group still refuses it.
        let req = atest::TestRequest::get().uri("/api/group/_/whoami");
        assert_eq!(call(cache, req).await.0, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn caches_successful_authentication_by_group_and_token_hash() {
        let cache = AuthenticationCache::new();
        cache.insert("ironmen", "valid-token-hash".to_owned(), 42);

        assert_eq!(cache.get("ironmen", "valid-token-hash"), Some(42));
        assert_eq!(cache.get("ironmen", "other-token-hash"), None);
        assert_eq!(cache.get("other-group", "valid-token-hash"), None);
    }
}
