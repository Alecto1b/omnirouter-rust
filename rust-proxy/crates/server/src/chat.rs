use crate::{Runtime, error::AppError};
use async_trait::async_trait;
use axum::{
    Json,
    extract::{FromRequest, OriginalUri, Request, State},
    http::{HeaderMap, Uri},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use futures_util::StreamExt;
use omniroute_core::types::{ChatCompletionRequest, ProviderConnection, ProviderResponse};
use serde_json::json;
use std::convert::Infallible;
#[path = "dispatch.rs"]
mod dispatch;
pub(crate) use dispatch::Dispatch;

/// Only trusted server-side policy can grant an already-selected connection.
/// No caller-supplied grant, base URL or request header configures the transport.
pub struct Grant {
    pub connection: ProviderConnection,
    pub upstream_model: String,
}

#[async_trait]
pub trait ChatAdmission: Send + Sync {
    async fn authorize(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
        request: &ChatCompletionRequest,
    ) -> Result<Grant, AppError>;
}

pub(crate) async fn completions(
    State(runtime): State<Runtime>,
    OriginalUri(uri): OriginalUri,
    req: Request,
) -> Result<Response, AppError> {
    let headers = req.headers().clone();
    // Authenticate BEFORE inspecting Content-Type or reading a byte, like the Node route.
    let key = if runtime.admission.is_none() {
        crate::auth::client(&runtime, &headers, "chat").await?
    } else {
        None
    };
    let Json(mut request) = match Json::<ChatCompletionRequest>::from_request(req, &runtime).await {
        Ok(v) => v,
        Err(e)
            if e.status() == axum::http::StatusCode::UNPROCESSABLE_ENTITY
                || e.status() == axum::http::StatusCode::BAD_REQUEST =>
        {
            return Err(AppError::InvalidRequest("invalid chat request".into()));
        }
        Err(e) => return Ok(e.into_response()),
    };
    request.history_scope = key.as_ref().map(|p| p.id.clone());
    for k in [
        "history_scope",
        "historyScope",
        "providerSpecificData",
        "connection",
        "base_url",
        "baseUrl",
        "headers",
        "api_key",
        "access_token",
        "refresh_token",
    ] {
        request.extra.remove(k);
    }
    if request.model.trim().is_empty() || request.messages.is_empty() {
        return Err(AppError::InvalidRequest(
            "model and messages are required".into(),
        ));
    }
    let upstream = dispatch::run(&runtime, &headers, &uri, key.as_ref(), &request).await?;
    match (request.stream, upstream) {
        (false, ProviderResponse::Json(response)) => Ok(Json(response).into_response()),
        (true, ProviderResponse::Stream(mut upstream)) => {
            let out = async_stream::stream! {
                while let Some(next) = upstream.next().await {
                    let Ok(event)=next.map_err(|_|()).and_then(|chunk|Event::default().json_data(&chunk).map_err(|_|())) else {
                        let error=json!({"error":{"message":"Upstream stream interrupted","type":"upstream_error"}});
                        yield Ok::<_,Infallible>(Event::default().data(error.to_string())); return;
                    };
                    yield Ok::<_,Infallible>(event);
                }
                yield Ok::<_,Infallible>(Event::default().data("[DONE]"));
            };
            Ok(Sse::new(out).into_response())
        }
        _ => Err(omniroute_core::error::UpstreamError::Protocol(
            "upstream response mode mismatch".into(),
        )
        .into()),
    }
}
