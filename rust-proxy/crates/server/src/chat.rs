use crate::{Runtime, error::AppError, responses};
use async_trait::async_trait;
use axum::{
    Json,
    extract::{FromRequest, OriginalUri, Request, State},
    http::{HeaderMap, HeaderValue, Uri},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use futures_util::StreamExt;
use omniroute_core::types::{
    ChatCompletionRequest, ProviderConnection, ProviderReply, ProviderResponse, StreamOptions,
};
use serde_json::json;
use std::convert::Infallible;
use std::time::Duration;
use tokio::time::timeout;
#[path = "dispatch.rs"]
mod dispatch;
#[path = "usage.rs"]
mod usage;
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
    let responses_api = uri.path().ends_with("/responses");
    let decoded = if responses_api {
        Json::<serde_json::Value>::from_request(req, &runtime)
            .await
            .map(|Json(body)| responses::request(body, &headers))
    } else {
        Json::<ChatCompletionRequest>::from_request(req, &runtime)
            .await
            .map(|Json(body)| Ok(body))
    };
    let mut request = match decoded {
        Ok(v) => v?,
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
        "codex_replay",
        "codexReplay",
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
    let stream = request.stream;
    let hide_usage = stream
        && runtime.admission.is_none()
        && request
            .stream_options
            .as_ref()
            .is_some_and(|options| !options.include_usage);
    if hide_usage {
        request.stream_options = Some(StreamOptions {
            include_usage: true,
        });
    }
    let response_model = responses_api.then(|| request.model.clone());
    let dispatch =
        async move { dispatch::run(&runtime, &headers, &uri, key.as_ref(), &request).await };
    if !stream {
        let reply = dispatch.await?;
        let ProviderResponse::Json(response) = reply.body else {
            return Err(mode_mismatch());
        };
        if let Some(model) = response_model {
            return Ok(with_turn_state(
                Json(responses::complete(model, response)?),
                reply.codex_turn_state,
            ));
        }
        return Ok(with_turn_state(Json(response), reply.codex_turn_state));
    }
    stream_response(dispatch, hide_usage, response_model).await
}

fn with_turn_state(body: impl IntoResponse, state: Option<HeaderValue>) -> Response {
    let mut response = body.into_response();
    if let Some(state) = state {
        response.headers_mut().insert("x-codex-turn-state", state);
    }
    response
}

fn mode_mismatch() -> AppError {
    omniroute_core::error::UpstreamError::Protocol("upstream response mode mismatch".into()).into()
}

async fn stream_response(
    dispatch: impl Future<Output = Result<ProviderReply, AppError>> + Send + 'static,
    hide_usage: bool,
    response_model: Option<String>,
) -> Result<Response, AppError> {
    let mut pending = Box::pin(async move {
        let reply = dispatch.await?;
        match reply.body {
            ProviderResponse::Stream(stream) => Ok((stream, reply.codex_turn_state)),
            ProviderResponse::Json(_) => Err(mode_mismatch()),
        }
    });
    let (ready, turn_state) = match timeout(Duration::from_secs(1), &mut pending).await {
        Ok(result) => {
            let (stream, state) = result?;
            (Some(stream), state)
        }
        Err(_) => (None, None),
    };
    let out = async_stream::stream! {
        let mut responses = response_model.map(responses::Events::new);
        if let Some(events) = &mut responses {
            for event in events.start() {
                yield Ok::<_, Infallible>(event);
            }
        }
        let mut upstream = if let Some(stream) = ready {
            stream
        } else {
            loop {
                if let Some(events) = &mut responses {
                    yield Ok(events.keepalive());
                } else {
                    yield Ok(Event::default().data(
                        r#"{"id":"chatcmpl-keepalive","object":"chat.completion.chunk","created":0,"model":"keepalive","choices":[{"index":0,"delta":{},"finish_reason":null}]}"#
                    ));
                }
                match timeout(Duration::from_millis(1500), &mut pending).await {
                    Err(_) => continue,
                    Ok(Ok((stream, _))) => break stream,
                    Ok(Err(error)) => {
                        if let Some(events) = &mut responses {
                            yield Ok(events.error(error.error_type()));
                            return;
                        }
                        let body = json!({"error":{"message":"Upstream request failed",
                            "type":error.error_type(),"code":error.status().as_u16()}});
                        yield Ok(Event::default().data(body.to_string()));
                        return;
                    }
                }
            }
        };
        while let Some(next) = upstream.next().await {
            if let Err(e) = &next {
                tracing::warn!(class = ?e.class(), status = e.client_status().as_u16(), "upstream stream interrupted");
            }
            if let Some(events) = &mut responses {
                let Some(batch) = next.ok().and_then(|chunk| events.push(chunk)) else {
                    yield Ok(events.error("upstream_error"));
                    return;
                };
                for event in batch {
                    yield Ok(event);
                }
                continue;
            }
            if hide_usage && next.as_ref().is_ok_and(|chunk| chunk.usage.is_some() && chunk.choices.is_empty()) {
                continue;
            }
            let Some(event) = next.ok().and_then(|mut chunk| {
                if hide_usage {
                    chunk.usage = None;
                }
                Event::default().json_data(&chunk).ok()
            }) else {
                let error = json!({"error":{"message":"Upstream stream interrupted","type":"upstream_error"}});
                yield Ok(Event::default().data(error.to_string()));
                return;
            };
            yield Ok(event);
        }
        if let Some(mut events) = responses {
            let Some(batch) = events.finish() else {
                yield Ok(events.error("upstream_error"));
                return;
            };
            for event in batch {
                yield Ok(event);
            }
        }
        yield Ok(Event::default().data("[DONE]"));
    };
    Ok(with_turn_state(Sse::new(out), turn_state))
}
