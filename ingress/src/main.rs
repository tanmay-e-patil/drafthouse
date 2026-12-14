use actix_cors::Cors;
use actix_web::{App, HttpMessage, HttpServer, dev::ServiceRequest, web};
use collab_core::DocStore;
use dal::{ScyllaDescriptor, postgres_txs::SqlxPostGresDescriptor};
use dashmap::DashMap;
use sqlx::postgres::PgPoolOptions;
use std::env;
use tokio::time::{Duration, interval};
use tracing_actix_web::{DefaultRootSpanBuilder, RootSpanBuilder, TracingLogger};
use tracing_subscriber::EnvFilter;

struct AppRootSpanBuilder;

impl RootSpanBuilder for AppRootSpanBuilder {
    fn on_request_start(request: &ServiceRequest) -> tracing::Span {
        let span = DefaultRootSpanBuilder::on_request_start(request);

        if let Some(claims) = request
            .headers()
            .get("Authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .and_then(|token| auth_core::jwt::verify_jwt(token).ok())
        {
            span.record("user_id", tracing::field::display(claims.sub));
            request.extensions_mut().insert(claims);
        }

        span
    }

    fn on_request_end<B: actix_web::body::MessageBody>(
        span: tracing::Span,
        outcome: &Result<actix_web::dev::ServiceResponse<B>, actix_web::Error>,
    ) {
        DefaultRootSpanBuilder::on_request_end(span, outcome);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(env_filter)
        .with_target(true)
        .init();

    let database_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://drafthouse:drafthouse@localhost:5432/drafthouse".into());
    let pg_max_connections: u32 = env::var("PG_MAX_CONNECTIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50);

    let pool = PgPoolOptions::new()
        .max_connections(pg_max_connections)
        .min_connections(5)
        .connect(&database_url)
        .await?;
    tracing::info!(
        max_connections = pg_max_connections,
        "Connected to Postgres"
    );

    let pg_dal = web::Data::new(SqlxPostGresDescriptor { pool });

    let scylla_dal = web::Data::new(Box::pin(ScyllaDescriptor::new()).await?);
    tracing::info!("Connected to ScyllaDB");

    let doc_store: web::Data<DocStore> = web::Data::new(DashMap::new());

    // Expose DocStore to the collab title-sync event subscriber
    collab_core::init_doc_store(doc_store.clone().into_inner());
    // Expose the Scylla DAL so deletion events can purge WAL/snapshots (#7)
    collab_core::init_collab_dal(std::sync::Arc::new(scylla_dal.get_ref().clone()));

    // Snapshot dirty rooms every 30s and evict rooms idle for five minutes.
    {
        let store = doc_store.clone();
        let dal = scylla_dal.get_ref().clone();
        tokio::spawn(async move {
            let mut ticker = interval(Duration::from_secs(
                collab_core::room::SNAPSHOT_INTERVAL_SECS,
            ));
            loop {
                ticker.tick().await;
                collab_core::snapshot::eviction_sweep(&dal, &store).await;
            }
        });
    }

    let bind_addr = env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
    tracing::info!(
        "App origin: {:?}",
        &env::var("APP_ORIGIN").expect("APP_ORIGIN must be set")
    );
    HttpServer::new(move || {
        let cors = Cors::default()
            .allowed_origin(&env::var("APP_ORIGIN").expect("APP_ORIGIN must be set"))
            .allowed_methods(vec!["GET", "POST", "PATCH", "DELETE", "OPTIONS"])
            .allowed_headers(vec![
                actix_web::http::header::AUTHORIZATION,
                actix_web::http::header::CONTENT_TYPE,
                actix_web::http::header::ACCEPT,
            ])
            .allow_any_header()
            .supports_credentials()
            .max_age(3600);

        App::new()
            .wrap(TracingLogger::<AppRootSpanBuilder>::new())
            .wrap(cors)
            .configure(|cfg| auth_networking::routes::configure(cfg, pg_dal.clone()))
            .configure(|cfg| {
                documents_networking::routes::configure(cfg, pg_dal.clone(), doc_store.clone())
            })
            .configure(|cfg| {
                collab_networking::routes::configure(
                    cfg,
                    pg_dal.clone(),
                    scylla_dal.clone(),
                    doc_store.clone(),
                )
            })
    })
    .bind(&bind_addr)?
    .run()
    .await?;

    Ok(())
}
