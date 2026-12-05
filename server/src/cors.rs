//! CORS: any origin may call the API with the methods and headers below.
//!
//! A preflight (`OPTIONS` with `Origin` and `Access-Control-Request-Method`) is answered
//! here without reaching the routes. Every other response gets
//! `Access-Control-Allow-Origin: *`, whether or not the request carried an
//! `Origin`. The header is then the same for every request, so any shared
//! cache (`/ge-prices` is `Cache-Control: public`) can serve a copy filled by
//! a request without `Origin` to a cross-origin browser, and no `Vary: Origin`
//! is needed.
//!
//! The hosted site calls the API from the same origin; CORS matters for
//! self-hosted setups that serve the frontend and API on different ports.

use actix_web::{
    body::{EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    http::{
        header::{self, HeaderValue},
        Method,
    },
    middleware::Next,
    Error, HttpResponse,
};

/// Sent in preflight responses and also the allow-lists they are checked
/// against: method names case-sensitively, header names case-insensitively.
const ALLOWED_METHODS_VALUE: &str = "GET, POST, DELETE, PUT, OPTIONS";
const ALLOWED_HEADERS_VALUE: &str = "authorization, accept, content-type, content-length";

const MAX_AGE_SECS: &str = "3600";

pub async fn middleware(
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<EitherBody<impl MessageBody>>, Error> {
    if let Some(requested_method) = preflight_method(&req) {
        let res = preflight_response(&req, requested_method);
        return Ok(req.into_response(res).map_into_right_body());
    }

    let mut res = next.call(req).await?;
    res.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    Ok(res.map_into_left_body())
}

/// The method a preflight asks about, if `req` is a preflight.
fn preflight_method(req: &ServiceRequest) -> Option<&HeaderValue> {
    if req.method() != Method::OPTIONS || !req.headers().contains_key(header::ORIGIN) {
        return None;
    }
    req.headers().get(header::ACCESS_CONTROL_REQUEST_METHOD)
}

fn preflight_response(req: &ServiceRequest, requested_method: &HeaderValue) -> HttpResponse {
    let method_allowed = ALLOWED_METHODS_VALUE
        .split(", ")
        .any(|m| m.as_bytes() == requested_method.as_bytes());
    if !method_allowed {
        return HttpResponse::BadRequest().body("Request method is not allowed.");
    }
    if !requested_headers_allowed(req) {
        return HttpResponse::BadRequest().body("Request header is not allowed.");
    }

    HttpResponse::Ok()
        .insert_header((header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"))
        .insert_header((header::ACCESS_CONTROL_ALLOW_METHODS, ALLOWED_METHODS_VALUE))
        .insert_header((header::ACCESS_CONTROL_ALLOW_HEADERS, ALLOWED_HEADERS_VALUE))
        .insert_header((header::ACCESS_CONTROL_MAX_AGE, MAX_AGE_SECS))
        .finish()
}

/// Whether every header named in `Access-Control-Request-Headers` is allowed.
fn requested_headers_allowed(req: &ServiceRequest) -> bool {
    let Some(value) = req.headers().get(header::ACCESS_CONTROL_REQUEST_HEADERS) else {
        return true;
    };
    let Ok(list) = value.to_str() else {
        return false;
    };
    list.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .all(|name| {
            ALLOWED_HEADERS_VALUE
                .split(", ")
                .any(|allowed| allowed.eq_ignore_ascii_case(name))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{body::MessageBody, http::StatusCode, middleware::from_fn, test, web, App};

    /// Send `req` through the middleware to a small app with one route.
    async fn call(req: test::TestRequest) -> ServiceResponse<impl MessageBody> {
        let app = test::init_service(
            App::new()
                .wrap(from_fn(middleware))
                .route("/api/thing", web::get().to(|| async { "hello" }))
                .route("/api/thing", web::post().to(|| async { "posted" })),
        )
        .await;
        test::call_service(&app, req.to_request()).await
    }

    fn header(res: &ServiceResponse<impl MessageBody>, name: header::HeaderName) -> Option<&str> {
        res.headers().get(name).map(|v| v.to_str().unwrap())
    }

    #[actix_web::test]
    async fn adds_wildcard_origin_to_cross_origin_requests() {
        let req = test::TestRequest::get()
            .uri("/api/thing")
            .insert_header((header::ORIGIN, "https://example.com"));
        let res = call(req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(header(&res, header::ACCESS_CONTROL_ALLOW_ORIGIN), Some("*"));
        assert_eq!(test::read_body(res).await, "hello");
    }

    #[actix_web::test]
    async fn adds_wildcard_origin_without_origin_header() {
        // A cache filled by this response must still work for cross-origin
        // browsers.
        let res = call(test::TestRequest::get().uri("/api/thing")).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(header(&res, header::ACCESS_CONTROL_ALLOW_ORIGIN), Some("*"));
    }

    #[actix_web::test]
    async fn adds_origin_to_error_responses() {
        let req = test::TestRequest::get()
            .uri("/api/missing")
            .insert_header((header::ORIGIN, "https://example.com"));
        let res = call(req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(header(&res, header::ACCESS_CONTROL_ALLOW_ORIGIN), Some("*"));
    }

    #[actix_web::test]
    async fn answers_preflight_without_reaching_routes() {
        let req = test::TestRequest::default()
            .method(Method::OPTIONS)
            .uri("/api/group/some-group/update-group-member")
            .insert_header((header::ORIGIN, "https://example.com"))
            .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "POST"))
            .insert_header((
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "Authorization, Content-Type",
            ));
        let res = call(req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(header(&res, header::ACCESS_CONTROL_ALLOW_ORIGIN), Some("*"));
        assert_eq!(
            header(&res, header::ACCESS_CONTROL_ALLOW_METHODS),
            Some(ALLOWED_METHODS_VALUE)
        );
        assert_eq!(
            header(&res, header::ACCESS_CONTROL_ALLOW_HEADERS),
            Some(ALLOWED_HEADERS_VALUE)
        );
        assert_eq!(header(&res, header::ACCESS_CONTROL_MAX_AGE), Some("3600"));
    }

    #[actix_web::test]
    async fn rejects_preflight_for_disallowed_method_or_header() {
        for (method, headers) in [("PATCH", None), ("GET", Some("x-custom-header"))] {
            let mut req = test::TestRequest::default()
                .method(Method::OPTIONS)
                .uri("/api/thing")
                .insert_header((header::ORIGIN, "https://example.com"))
                .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, method));
            if let Some(headers) = headers {
                req = req.insert_header((header::ACCESS_CONTROL_REQUEST_HEADERS, headers));
            }
            let res = call(req).await;
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "{method} {headers:?}"
            );
            assert_eq!(header(&res, header::ACCESS_CONTROL_ALLOW_ORIGIN), None);
        }
    }

    #[actix_web::test]
    async fn plain_options_is_not_a_preflight() {
        let req = test::TestRequest::default()
            .method(Method::OPTIONS)
            .uri("/api/thing")
            .insert_header((header::ORIGIN, "https://example.com"));
        let res = call(req).await;
        // Reaches the router, which has no OPTIONS route.
        assert_ne!(res.status(), StatusCode::OK);
        assert_eq!(header(&res, header::ACCESS_CONTROL_ALLOW_ORIGIN), Some("*"));
    }

    #[actix_web::test]
    async fn options_without_origin_is_not_a_preflight() {
        // Only browsers send preflights, and they always send `Origin`.
        let req = test::TestRequest::default()
            .method(Method::OPTIONS)
            .uri("/api/thing")
            .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "PATCH"));
        let res = call(req).await;
        // Reaches the router instead of the preflight's 400.
        assert_ne!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(header(&res, header::ACCESS_CONTROL_ALLOW_METHODS), None);
    }
}
