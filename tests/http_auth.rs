use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use stateset_warehouse::{
    api::{router, App},
    integrations::Connections,
    store::{Identity, Store},
};
use std::sync::Arc;
use tower::ServiceExt;
fn app() -> axum::Router {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .expect("lazy config");
    router(App {
        store: Store { pool },
        credentials: Arc::new(vec![(
            "viewer-test-key".into(),
            Identity {
                tenant: "tenant-a".into(),
                actor: "reader".into(),
                role: "viewer".into(),
            },
        )]),
        demo: false,
        connections: Connections::default(),
    })
}
#[tokio::test]
async fn health_is_public_but_warehouse_data_is_not() {
    let r = app()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::OK);
    let r = app()
        .oneshot(
            Request::builder()
                .uri("/v1/warehouses")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}
#[tokio::test]
async fn fake_tenant_headers_never_replace_identity() {
    let r = app()
        .oneshot(
            Request::builder()
                .uri("/v1/session")
                .header("Authorization", "Bearer viewer-test-key")
                .header("X-Tenant-ID", "victim")
                .header("X-Role", "admin")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["cache-control"], "no-store");
    let bytes = http_body_util::BodyExt::collect(r.into_body())
        .await
        .expect("body")
        .to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    assert_eq!(json["identity"]["tenant"], "tenant-a");
    assert_eq!(json["identity"]["role"], "viewer");
    assert_eq!(json["default_warehouse_id"], "wh-main");
}
#[tokio::test]
async fn viewer_command_is_rejected_before_database_access() {
    let r=app().oneshot(Request::builder().method("POST").uri("/v1/warehouses/wh-main/commands").header("Authorization","Bearer viewer-test-key").header("Content-Type","application/json").body(Body::from(r#"{"request_id":"request-1234","expected_version":0,"command":{"type":"allocate","order_id":"1"}}"#)).expect("request")).await.expect("response");
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn api_errors_and_successes_have_private_caching_and_unforgeable_correlation() {
    let forged = "00000000-0000-4000-8000-000000000001";
    let mut ids = std::collections::HashSet::new();
    for (path, credential, expected) in [
        ("/v1/session", false, StatusCode::UNAUTHORIZED),
        ("/v1/session", true, StatusCode::OK),
        ("/v1/missing-api", false, StatusCode::UNAUTHORIZED),
        ("/v1/missing-api", true, StatusCode::NOT_FOUND),
        ("/v1/", false, StatusCode::UNAUTHORIZED),
        ("/v1/", true, StatusCode::NOT_FOUND),
    ] {
        let mut request = Request::builder().uri(path).header("X-Request-ID", forged);
        if credential {
            request = request.header("Authorization", "Bearer viewer-test-key");
        }
        let response = app()
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("response");
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(response.headers()["x-frame-options"], "DENY");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        let policy = response.headers()["content-security-policy"]
            .to_str()
            .expect("CSP");
        assert!(policy.contains("script-src 'self'"));
        assert!(policy.contains("frame-ancestors 'none'"));
        let id = response.headers()["x-request-id"]
            .to_str()
            .expect("request ID")
            .to_string();
        uuid::Uuid::parse_str(&id).expect("server-generated UUID");
        assert_ne!(id, forged);
        assert!(ids.insert(id));
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice::<serde_json::Value>(&bytes)
            .expect("API response is JSON, never SPA HTML");
    }
}

#[tokio::test]
async fn database_unavailability_fails_readiness_within_a_bounded_deadline() {
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        app().oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await
    .expect("readiness must not wait for the pool's full connection timeout")
    .expect("response");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let response = app()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("liveness response");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn replenishment_planning_denies_viewers_before_database_access() {
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/warehouses/wh-main/replenishment/plan")
                .header("Authorization", "Bearer viewer-test-key")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"rules":[]}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn facility_admission_rejects_nonadministrators_without_database_access() {
    for role in ["viewer", "operator", "oms", "tms", "unknown"] {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .expect("lazy pool");
        let router = router(App {
            store: Store { pool },
            credentials: Arc::new(vec![(
                "facility-role-key".into(),
                Identity {
                    tenant: "facility-role-tenant".into(),
                    actor: "facility-role-actor".into(),
                    role: role.into(),
                },
            )]),
            demo: false,
            connections: Connections::default(),
        });
        let body = serde_json::json!({"request_id":"facility-role-request","expected_version":0,"command":{"type":"create_warehouse","code":"TEST","name":"Test facility","city":"Test","timezone":"UTC"}});
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/warehouses/wh-new/commands")
                    .header("Authorization", "Bearer facility-role-key")
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{role}");
    }
}

#[tokio::test]
async fn warehouse_directory_rejects_bad_or_scope_override_queries_without_database_access() {
    for query in [
        "limit=0",
        "limit=101",
        "limit=bad",
        "limit=1&limit=2",
        "after=%0A",
        "tenant=other",
        "actor=other",
    ] {
        let response = app()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/warehouses?{query}"))
                    .header("Authorization", "Bearer viewer-test-key")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{query}"
        );
    }
}

#[tokio::test]
async fn metrics_role_is_isolated_to_metrics_and_runtime_endpoints() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .expect("lazy pool");
    let app = router(App {
        store: Store { pool },
        credentials: Arc::new(vec![
            (
                "metrics-scraper-key".into(),
                Identity {
                    tenant: "tenant-a".into(),
                    actor: "scraper:prom".into(),
                    role: "metrics".into(),
                },
            ),
            (
                "viewer-key".into(),
                Identity {
                    tenant: "tenant-a".into(),
                    actor: "reader:bob".into(),
                    role: "viewer".into(),
                },
            ),
        ]),
        demo: false,
        connections: Connections::default(),
    });
    // Metrics role can read runtime telemetry without touching warehouse data.
    let ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/operations/runtime")
                .header("Authorization", "Bearer metrics-scraper-key")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(ok.status(), StatusCode::OK);
    let body = http_body_util::BodyExt::collect(ok.into_body())
        .await
        .expect("body")
        .to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(json["schema_version"], 1);
    assert!(json["db_pool"]["connections"].is_number());
    assert!(json["http"]["ok_2xx_3xx"].is_number());

    // Viewer cannot read runtime telemetry.
    let denied_viewer = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/operations/runtime")
                .header("Authorization", "Bearer viewer-key")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(denied_viewer.status(), StatusCode::FORBIDDEN);

    // Metrics role cannot access warehouses, session, commands, or MCP.
    for (method, path) in [
        ("GET", "/v1/session"),
        ("GET", "/v1/warehouses"),
        ("GET", "/v1/warehouses/wh-main"),
        ("POST", "/v1/warehouses/wh-main/commands"),
        ("POST", "/mcp"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("Authorization", "Bearer metrics-scraper-key")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
}

#[tokio::test]
async fn rate_limiter_enforces_per_principal_burst_with_retry_after() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
        .expect("lazy pool");
    let app = router(App {
        store: Store { pool },
        credentials: Arc::new(vec![
            (
                "alice-key".into(),
                Identity {
                    tenant: "tenant-a".into(),
                    actor: "alice".into(),
                    role: "viewer".into(),
                },
            ),
            (
                "bob-key".into(),
                Identity {
                    tenant: "tenant-a".into(),
                    actor: "bob".into(),
                    role: "viewer".into(),
                },
            ),
        ]),
        demo: false,
        connections: Connections::default(),
    });
    let mut saw_429 = false;
    for _ in 0..220 {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/warehouses/wh-main/replenishment/plan")
                    .header("Authorization", "Bearer alice-key")
                    .header("Content-Type", "application/json")
                    .body(Body::from(r#"{"rules":[]}"#))
                    .expect("request"),
            )
            .await
            .expect("response");
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(resp.headers()["retry-after"], "1");
            saw_429 = true;
            break;
        }
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
    assert!(saw_429, "exhausting principal burst must trigger HTTP 429");

    // Separate principal on the same router keeps its own independent bucket.
    let bob = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/warehouses/wh-main/replenishment/plan")
                .header("Authorization", "Bearer bob-key")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"rules":[]}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(bob.status(), StatusCode::FORBIDDEN);
}

#[test]
fn carrier_label_validation_blocks_ssrf_and_metadata_urls() {
    use stateset_warehouse::carrier_labels::{validate, Label, RecordRequest};
    for bad in [
        "https://169.254.169.254/latest/meta-data",
        "https://metadata.google.internal/computeMetadata/v1/",
        "https://10.0.0.5/internal-label.pdf",
        "https://127.0.0.1/local-label.pdf",
        "https://[::ffff:169.254.169.254]/meta",
    ] {
        let req = RecordRequest {
            carrier: "UPS".into(),
            service: "Ground".into(),
            tracking_number: "1Z999AA10123456784".into(),
            rate: None,
            carton: None,
            label: Label::Url { url: bad.into() },
        };
        let err = validate(&req).expect_err(&format!("expected SSRF block for {bad}"));
        assert_eq!(err.status, 422, "{bad}: {}", err.message);
    }
    let ok_req = RecordRequest {
        carrier: "UPS".into(),
        service: "Ground".into(),
        tracking_number: "1Z999AA10123456784".into(),
        rate: None,
        carton: None,
        label: Label::Url {
            url: "https://labels.example.com/1Z999AA10123456784.pdf".into(),
        },
    };
    assert!(validate(&ok_req).is_ok());
}
