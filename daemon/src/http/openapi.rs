use axum::http::StatusCode;
use axum::response::IntoResponse;
use std::sync::LazyLock;

/// The repository's `openapi.json`, without what only the ESP32 board has.
static OPENAPI: LazyLock<String> = LazyLock::new(|| {
    let text = include_str!("../../../openapi.json");
    let mut spec: serde_json::Value =
        serde_json::from_str(&text.replace("{{version}}", env!("CARGO_PKG_VERSION")))
            .expect("openapi.json is valid");
    if let Some(paths) = spec["paths"].as_object_mut() {
        paths.retain(|_, path| path["x-esp32-only"] != true);
    }
    spec.to_string()
});

pub(super) async fn openapi() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        OPENAPI.as_str(),
    )
}

/// The repository's `llms.txt`, an API reference for LLM clients.
pub(super) async fn llms_txt() -> impl IntoResponse {
    (StatusCode::OK, include_str!("../../../llms.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn llms_txt_serves_the_repository_reference() {
        let response = llms_txt().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body.starts_with(b"# minidsp-open\n\n> Controller for MiniDSP"));
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("## Common mistakes")
        );
    }

    #[tokio::test]
    async fn openapi_documents_exactly_the_routes_served() {
        let routes: std::collections::BTreeSet<&str> = include_str!("routes.rs")
            .split(".route(")
            .skip(1)
            .filter_map(|call| call.split('"').nth(1))
            .collect();
        let response = openapi().await.into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let spec: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let documented: std::collections::BTreeSet<&str> = spec["paths"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(documented, routes);
    }
}
