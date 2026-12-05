use server::auth_middleware::AuthenticateMiddlewareFactory;
use server::authed;
use server::config::Config;
use server::db;
use server::models;
use server::telemetry;
use server::unauthed;
use server::update_batcher;

use actix_cors::Cors;
use actix_web::{http::header, middleware, web, App, HttpServer};
use deadpool_postgres::Pool;
use opentelemetry::KeyValue;
use tokio::sync::mpsc;
use tokio_postgres::NoTls;

use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let config = Config::from_env().unwrap();
    // Flushes buffered spans/metrics/logs when dropped, on every return path.
    let _telemetry = telemetry::init(&config);
    let pool = config.pg.create_pool(None, NoTls).unwrap();

    let mut client = pool.get().await.unwrap();
    db::update_schema(&mut client).await.unwrap();

    unauthed::start_ge_updater();
    unauthed::start_skills_aggregator(pool.clone());

    let update_batcher_pool = config.pg.create_pool(None, NoTls).unwrap();
    let auth_cache = std::sync::Arc::new(server::auth_middleware::AuthenticationCache::new());
    let (tx, rx) = mpsc::channel::<models::GroupMember>(10000);
    register_gauges(
        [
            ("api", pool.clone()),
            ("update_batcher", update_batcher_pool.clone()),
        ],
        &tx,
        auth_cache.clone(),
    );
    tokio::spawn(async move {
        update_batcher::background_worker(update_batcher_pool, rx, None).await;
    });

    HttpServer::new(move || {
        let unauthed_scope = web::scope("/api")
            .service(unauthed::create_group)
            .service(unauthed::get_ge_prices)
            .service(unauthed::captcha_enabled);
        let authed_scope = web::scope("/api/group/{group_name}")
            .wrap(AuthenticateMiddlewareFactory::new(auth_cache.clone()))
            .service(authed::update_group_member)
            .service(authed::get_group_data)
            .service(authed::add_group_member)
            .service(authed::delete_group_member)
            .service(authed::rename_group_member)
            .service(authed::am_i_logged_in)
            .service(authed::am_i_in_group)
            .service(authed::get_skill_data)
            .service(authed::get_collection_log);
        let json_config = web::JsonConfig::default().limit(100000);
        let cors = Cors::default()
            .allow_any_origin()
            .send_wildcard()
            .allowed_methods(vec!["GET", "POST", "DELETE", "PUT", "OPTIONS"])
            .allowed_headers(vec![
                header::AUTHORIZATION,
                header::ACCEPT,
                header::CONTENT_TYPE,
                header::CONTENT_LENGTH,
            ])
            .max_age(3600);
        App::new()
            .wrap(middleware::Compress::default())
            .wrap(cors)
            .wrap(middleware::from_fn(telemetry::http_middleware))
            .app_data(web::PayloadConfig::new(100000))
            .app_data(json_config)
            .app_data(web::Data::new(pool.clone()))
            .app_data(web::Data::new(config.clone()))
            .app_data(web::Data::new(tx.clone()))
            .service(authed_scope)
            .service(unauthed_scope)
    })
    .bind(("0.0.0.0", 8080))?
    .run()
    .await
}

/// Observable gauges, read by the metrics exporter on each collection
/// interval rather than on the request path.
fn register_gauges(
    pools: [(&'static str, Pool); 2],
    tx: &mpsc::Sender<models::GroupMember>,
    auth_cache: std::sync::Arc<server::auth_middleware::AuthenticationCache>,
) {
    let meter = telemetry::meter();

    let conn_pools = pools.clone();
    meter
        .i64_observable_gauge("db.client.connection.count")
        .with_description("Postgres pool connections by state")
        .with_callback(move |obs| {
            for (name, pool) in &conn_pools {
                let status = pool.status();
                let idle = status.available as i64;
                let used = status.size as i64 - idle;
                obs.observe(
                    used,
                    &[KeyValue::new("pool", *name), KeyValue::new("state", "used")],
                );
                obs.observe(
                    idle,
                    &[KeyValue::new("pool", *name), KeyValue::new("state", "idle")],
                );
            }
        })
        .build();
    meter
        .i64_observable_gauge("db.client.connection.pending_requests")
        .with_description("Tasks waiting for a Postgres pool connection")
        .with_callback(move |obs| {
            for (name, pool) in &pools {
                obs.observe(
                    pool.status().waiting as i64,
                    &[KeyValue::new("pool", *name)],
                );
            }
        })
        .build();

    let weak_tx = tx.downgrade();
    meter
        .i64_observable_gauge("gim.update_batcher.queue.depth")
        .with_description("Member updates waiting in the batcher channel")
        .with_callback(move |obs| {
            if let Some(tx) = weak_tx.upgrade() {
                obs.observe((tx.max_capacity() - tx.capacity()) as i64, &[]);
            }
        })
        .build();

    meter
        .i64_observable_gauge("gim.auth_cache.entries")
        .with_description("Entries in the authentication cache")
        .with_callback(move |obs| obs.observe(auth_cache.entry_count() as i64, &[]))
        .build();
}
