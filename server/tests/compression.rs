//! Responses are compressed with gzip, the only encoding compiled in. Clients
//! (and Cloudflare, which asks the origin for `br, gzip`) that prefer brotli
//! must still get gzip rather than an uncompressed or broken response.

use actix_web::{http::header, middleware::Compress, test, web, App, HttpResponse};

const BODY: &str = "a fairly compressible body, repeated. a fairly compressible body, repeated. \
                    a fairly compressible body, repeated. a fairly compressible body, repeated.";

async fn content_encoding(accept_encoding: Option<&str>) -> Option<String> {
    let app = test::init_service(App::new().wrap(Compress::default()).route(
        "/",
        web::get().to(|| async {
            HttpResponse::Ok()
                .content_type("application/json")
                .body(BODY)
        }),
    ))
    .await;
    let mut req = test::TestRequest::get().uri("/");
    if let Some(accept_encoding) = accept_encoding {
        req = req.insert_header((header::ACCEPT_ENCODING, accept_encoding));
    }
    let res = test::call_service(&app, req.to_request()).await;
    assert!(res.status().is_success());
    res.headers()
        .get(header::CONTENT_ENCODING)
        .map(|v| v.to_str().unwrap().to_owned())
}

#[actix_web::test]
async fn gzip_is_used_when_accepted() {
    assert_eq!(
        content_encoding(Some("gzip")).await.as_deref(),
        Some("gzip")
    );
    assert_eq!(
        content_encoding(Some("br, gzip, zstd")).await.as_deref(),
        Some("gzip")
    );
    assert_eq!(
        content_encoding(Some("gzip, deflate, br, zstd"))
            .await
            .as_deref(),
        Some("gzip")
    );
}

#[actix_web::test]
async fn uncompressed_when_gzip_not_accepted() {
    assert_eq!(content_encoding(None).await, None);
    assert_eq!(content_encoding(Some("br")).await, None);
}
