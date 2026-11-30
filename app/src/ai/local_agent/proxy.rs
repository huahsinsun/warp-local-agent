use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::{Router, routing};
use futures::{StreamExt as _, TryStreamExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use super::{ModelConfig, Problem};

const CHAT_COMPLETIONS_ROUTE: &str = "/v1/chat/completions";

/// Keeps the upstream key in Warp. Pi receives only a token for its own loopback route.
pub(super) struct ModelProxy {
    pub base_url: String,
    pub token: String,
    failure: Arc<Mutex<Option<Problem>>>,
    cancellation: CancellationToken,
    server: JoinHandle<()>,
}

impl ModelProxy {
    pub async fn start(
        config: &ModelConfig,
        authorization: Option<HeaderValue>,
    ) -> Result<Self, Problem> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(180))
            .build()
            .map_err(|_| Problem::EndpointUnavailable)?;
        let address = config.chat_completions_url()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| Problem::EndpointUnavailable)?;
        let base_url = format!(
            "http://{}/v1",
            listener
                .local_addr()
                .map_err(|_| Problem::EndpointUnavailable)?
        );
        let token = Uuid::new_v4().to_string();
        let proxy_authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Problem::EndpointUnavailable)?;
        let failure = Arc::new(Mutex::new(None));
        let cancellation = CancellationToken::new();
        let router = Router::new()
            .route(CHAT_COMPLETIONS_ROUTE, routing::post(forward))
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
            .with_state(ProxyState {
                client,
                address,
                authorization,
                proxy_authorization,
                failure: failure.clone(),
                cancellation: cancellation.clone(),
            });
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self {
            base_url,
            token,
            failure,
            cancellation,
            server,
        })
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn take_failure(&self) -> Option<Problem> {
        self.failure
            .lock()
            .ok()
            .and_then(|mut failure| failure.take())
    }
}

impl Drop for ModelProxy {
    fn drop(&mut self) {
        self.cancel();
        self.server.abort();
    }
}

#[derive(Clone)]
struct ProxyState {
    client: reqwest::Client,
    address: Url,
    authorization: Option<HeaderValue>,
    proxy_authorization: HeaderValue,
    failure: Arc<Mutex<Option<Problem>>>,
    cancellation: CancellationToken,
}

impl ProxyState {
    fn record_failure(&self, problem: Problem) {
        if let Ok(mut failure) = self.failure.lock() {
            *failure = Some(problem);
        }
    }
}

async fn forward(State(state): State<ProxyState>, headers: HeaderMap, body: Bytes) -> Response {
    if headers.get(AUTHORIZATION) != Some(&state.proxy_authorization) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    let mut request = state
        .client
        .post(state.address.clone())
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "text/event-stream")
        .body(body);
    if let Some(authorization) = &state.authorization {
        request = request.header(AUTHORIZATION, authorization.clone());
    }
    let response = tokio::select! {
        biased;
        _ = state.cancellation.cancelled() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        response = request.send() => response,
    };
    let response = match response {
        Ok(response) => response,
        Err(_) => {
            state.record_failure(Problem::EndpointUnavailable);
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    let status = response.status();
    if !status.is_success() {
        let problem = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Problem::EndpointUnauthorized,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                Problem::EndpointBusy
            }
            StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT => Problem::EndpointUnavailable,
            _ => Problem::EndpointRejected,
        };
        state.record_failure(problem);
        // An upstream error body can echo Authorization or request content.
        return StatusCode::BAD_REQUEST.into_response();
    }
    if !response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
    {
        state.record_failure(Problem::EndpointRejected);
        return StatusCode::BAD_REQUEST.into_response();
    }

    let stream = response
        .bytes_stream()
        .take_until(state.cancellation.clone().cancelled_owned())
        .map_err(move |_| {
            state.record_failure(Problem::EndpointUnavailable);
            std::io::Error::other("model stream interrupted")
        });
    (
        [(CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}
