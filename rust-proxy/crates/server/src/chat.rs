use crate::{Runtime, error::AppError};
use async_trait::async_trait;
use axum::{
    Json,
    extract::{OriginalUri, State},
    http::{HeaderMap, Uri},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use futures_util::StreamExt;
use omniroute_core::types::{ChatCompletionRequest, ProviderConnection, ProviderResponse};
use serde_json::json;
use std::{convert::Infallible, sync::Arc};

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

pub(crate) struct PendingPolicy;
#[async_trait]
impl ChatAdmission for PendingPolicy {
    async fn authorize(
        &self,
        _: &HeaderMap,
        _: &Uri,
        _: &ChatCompletionRequest,
    ) -> Result<Grant, AppError> {
        Err(AppError::NotReady)
    }
}

pub(crate) async fn completions(
    State(runtime): State<Runtime>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(request): Json<ChatCompletionRequest>,
) -> Result<Response, AppError> {
    let grant = runtime
        .admission
        .authorize(&headers, &uri, &request)
        .await?;
    if grant.upstream_model.trim().is_empty() || !grant.connection.is_active {
        return Err(AppError::Unauthorized);
    }
    let Some(executor) = runtime
        .app
        .providers
        .get(grant.connection.provider)
        .map(Arc::clone)
    else {
        return Err(AppError::NoAvailableAccount(grant.connection.provider));
    };
    match (
        request.stream,
        executor
            .execute(&grant.connection, &grant.upstream_model, &request)
            .await?,
    ) {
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
