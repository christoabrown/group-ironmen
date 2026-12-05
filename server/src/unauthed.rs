use crate::config::Config;
use crate::db;
use crate::error::ApiError;
use crate::models::{CaptchaVerifyResponse, CreateGroup, GEPrices, WikiGEPrices};
use crate::telemetry;
use crate::validators::valid_name;
use actix_web::{get, post, web, web::Bytes, Error, HttpResponse};
use deadpool_postgres::{Client, Pool};
use std::sync::RwLock;
use std::time::Duration;
use tokio::{task, time};
use tracing::Instrument;

/// Latest prices as serialized JSON. Replaced every few hours; cloning
/// `Bytes` only bumps a reference count, so readers hold the lock briefly.
static GE_PRICES: RwLock<Bytes> = RwLock::new(Bytes::new());

fn store_ge_prices(json: String) {
    *GE_PRICES.write().unwrap_or_else(|e| e.into_inner()) = Bytes::from(json);
}

fn load_ge_prices() -> Bytes {
    GE_PRICES.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub async fn fetch_latest_prices() -> Result<WikiGEPrices, ApiError> {
    let wiki_ge_prices = task::spawn_blocking(|| {
        ureq::get("https://prices.runescape.wiki/api/v1/osrs/latest")
            .header("User-Agent", "Group Ironmen - Dprk#8740")
            .call()
            .map_err(ApiError::UreqError)?
            .body_mut()
            .read_json::<WikiGEPrices>()
            .map_err(ApiError::UreqError)
    })
    .await
    .unwrap()?;

    Ok(wiki_ge_prices)
}

pub async fn update_ge_prices() -> Result<(), ApiError> {
    let wiki_ge_prices = fetch_latest_prices().await?;
    let mut ge_prices: GEPrices = std::collections::HashMap::new();
    for (item_id, wiki_ge_price) in wiki_ge_prices.data {
        let mut avg_ge_price: i64 = 0;
        if let Some(high) = wiki_ge_price.high {
            avg_ge_price = high
        }
        if let Some(low) = wiki_ge_price.low {
            if avg_ge_price > 0 {
                avg_ge_price = (avg_ge_price + low) / 2
            } else {
                avg_ge_price = low
            }
        }

        ge_prices.insert(item_id, avg_ge_price);
    }

    store_ge_prices(serde_json::to_string(&ge_prices)?);

    Ok(())
}

pub fn start_ge_updater() {
    task::spawn(async {
        let mut interval = time::interval(Duration::from_secs(14400));

        loop {
            interval.tick().await;
            // Background jobs run a few dozen times a day, so each run is
            // traced whenever tracing is on, rather than head-sampled.
            run_ge_prices_job()
                .instrument(crate::root_span!(
                    telemetry::tracing_enabled(),
                    "job.ge_prices"
                ))
                .await;
        }
    });
}

/// Same shape as [`run_skills_jobs`]: the work runs in a child span of the
/// job's root span, which carries the failure.
async fn run_ge_prices_job() {
    tracing::info!("Fetching latest ge prices");
    telemetry::run_job(
        "ge_prices",
        "Failed to fetch latest ge prices",
        crate::child_span!("job.ge_prices.update"),
        update_ge_prices(),
    )
    .await;
}

pub fn start_skills_aggregator(db_pool: Pool) {
    task::spawn(async move {
        let mut interval = time::interval(Duration::from_secs(1800));

        loop {
            interval.tick().await;
            run_skills_jobs(&db_pool)
                .instrument(crate::root_span!(
                    telemetry::tracing_enabled(),
                    "job.skills"
                ))
                .await;
        }
    });
}

async fn run_skills_jobs(db_pool: &Pool) {
    tracing::info!("Running skill aggregator");
    let mut client = match db_pool.get().await {
        Ok(client) => client,
        Err(err) => {
            tracing::error!(error = %err, "Failed to get db client");
            return;
        }
    };

    // Each job gets its own child span carrying its own error.
    telemetry::run_job(
        "skills_aggregate",
        "Failed to aggregate skills",
        crate::child_span!("job.skills.aggregate"),
        db::aggregate_skills(&mut client),
    )
    .await;
    telemetry::run_job(
        "skills_retention",
        "Failed to apply skills retention",
        crate::child_span!("job.skills.retention"),
        db::apply_skills_retention(&mut client),
    )
    .await;
}

#[get("/ge-prices")]
pub async fn get_ge_prices() -> Result<HttpResponse, Error> {
    let res = load_ge_prices();
    // Nothing has been fetched yet (fresh start or the wiki is down). Don't
    // hand out an empty body under a day-long public cache lifetime.
    if res.is_empty() {
        return Ok(HttpResponse::ServiceUnavailable()
            .append_header(("Cache-Control", "no-store"))
            .append_header(("Retry-After", "60"))
            .body("GE prices not loaded yet"));
    }

    Ok(HttpResponse::Ok()
        .append_header(("Cache-Control", "public, max-age=86400"))
        .content_type("application/json")
        .body(res))
}

pub async fn verify_captcha(
    response: &str,
    secret: &str,
) -> Result<CaptchaVerifyResponse, ApiError> {
    let response = response.to_owned();
    let secret = secret.to_owned();
    let captcha_verify_response = task::spawn_blocking(move || {
        ureq::post("https://hcaptcha.com/siteverify")
            .send_form([("response", response.as_str()), ("secret", secret.as_str())])
            .map_err(ApiError::UreqError)?
            .body_mut()
            .read_json::<CaptchaVerifyResponse>()
            .map_err(ApiError::UreqError)
    })
    .await
    .unwrap()?;

    Ok(captcha_verify_response)
}

#[post("/create-group")]
pub async fn create_group(
    create_group: web::Json<CreateGroup>,
    db_pool: web::Data<Pool>,
    config: web::Data<Config>,
) -> Result<HttpResponse, Error> {
    let mut create_group_inner = create_group.into_inner();

    if config.hcaptcha.enabled {
        let captcha_verify_response = verify_captcha(
            &create_group_inner.captcha_response,
            &config.hcaptcha.secret,
        )
        .await?;
        if !captcha_verify_response.success {
            return Ok(HttpResponse::BadRequest().body("Captcha response verification failed"));
        }
    }

    if create_group_inner.member_names.len() > 5 {
        return Ok(HttpResponse::BadRequest().body("Too many member names provided"));
    }

    create_group_inner.name = create_group_inner.name.trim().to_string();
    if !valid_name(&create_group_inner.name) {
        return Ok(HttpResponse::BadRequest().body("Provided group name is not valid"));
    }

    create_group_inner
        .member_names
        .retain(|member_name| !member_name.trim().is_empty());
    for member_name in &create_group_inner.member_names {
        if !valid_name(member_name) {
            return Ok(HttpResponse::BadRequest()
                .body(format!("Member name {} is not valid", member_name)));
        }
    }

    let mut client: Client = db_pool.get().await.map_err(ApiError::PoolError)?;
    db::create_group(&mut client, &create_group_inner).await?;
    Ok(HttpResponse::Created().json(&create_group_inner))
}

#[get("captcha-enabled")]
pub async fn captcha_enabled(config: web::Data<Config>) -> Result<HttpResponse, Error> {
    Ok(HttpResponse::Ok().json(&config.hcaptcha))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{
        http::{header, StatusCode},
        test, App,
    };

    #[actix_web::test]
    async fn ge_prices_serves_latest_stored_json() {
        let app = test::init_service(App::new().service(get_ge_prices)).await;
        let get = || test::TestRequest::get().uri("/ge-prices").to_request();

        let res = test::call_service(&app, get()).await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        store_ge_prices(r#"{"4151":1500000}"#.to_owned());
        let res = test::call_service(&app, get()).await;
        assert!(res.status().is_success());
        assert_eq!(
            res.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert_eq!(
            res.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=86400"
        );
        assert_eq!(test::read_body(res).await, r#"{"4151":1500000}"#);

        store_ge_prices(r#"{"4151":1400000}"#.to_owned());
        let res = test::call_service(&app, get()).await;
        assert_eq!(test::read_body(res).await, r#"{"4151":1400000}"#);
    }
}
