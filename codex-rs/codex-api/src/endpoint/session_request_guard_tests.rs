use super::*;
use crate::AuthError;
use crate::AuthProvider;
use crate::GuardedRequestBody;
use crate::RequestAttemptPermit;
use bytes::Bytes;
use http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Default)]
struct State {
    reserved: u32,
    sent: u32,
    cancelled: u32,
    requests: Vec<Value>,
}
#[derive(Clone)]
struct Guard(Arc<Mutex<State>>);
struct Permit {
    state: Arc<Mutex<State>>,
    committed: bool,
}
impl RequestBodyGuard for Guard {
    fn prepare(&self, baseline: &[u8]) -> Option<GuardedRequestBody> {
        let mut state = self.0.lock().unwrap();
        if state.reserved >= 2 {
            return None;
        }
        state.reserved += 1;
        let mut value: Value = serde_json::from_slice(baseline).unwrap();
        value["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"temporary":"card"}));
        Some(GuardedRequestBody {
            body: EncodedJsonBody::encode(&value).unwrap(),
            permit: Box::new(Permit {
                state: self.0.clone(),
                committed: false,
            }),
        })
    }
}
impl RequestAttemptPermit for Permit {
    fn commit(&mut self) -> bool {
        self.committed = true;
        self.state.lock().unwrap().sent += 1;
        true
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if !self.committed {
            let mut state = self.state.lock().unwrap();
            state.reserved -= 1;
            state.cancelled += 1;
        }
    }
}
#[derive(Clone)]
struct Transport(Arc<Mutex<State>>);
impl HttpTransport for Transport {
    async fn execute(&self, _: Request) -> Result<Response, TransportError> {
        Err(TransportError::Build("unexpected execute".into()))
    }
    async fn stream(&self, request: Request) -> Result<StreamResponse, TransportError> {
        let body = request.prepare_body_for_send().unwrap();
        let value: Value = serde_json::from_slice(body.body.as_deref().unwrap()).unwrap();
        let mut state = self.0.lock().unwrap();
        state.requests.push(value);
        if state.requests.len() < 3 {
            return Err(TransportError::Network("retry".into()));
        }
        Ok(StreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            bytes: Box::pin(futures::stream::iter(
                Vec::<Result<Bytes, TransportError>>::new(),
            )),
        })
    }
}
struct Auth {
    reject: bool,
}
impl AuthProvider for Auth {
    fn add_auth_headers(&self, _: &mut HeaderMap) -> Result<(), AuthError> {
        if self.reject {
            Err(AuthError::Build("rejected before send".into()))
        } else {
            Ok(())
        }
    }
}
fn session(state: Arc<Mutex<State>>, reject_auth: bool) -> EndpointSession<Transport> {
    EndpointSession::new(
        Transport(state),
        Provider {
            name: "guard-test".into(),
            base_url: "https://example.com/v1".into(),
            query_params: None,
            headers: HeaderMap::new(),
            retry: crate::RetryConfig {
                max_attempts: 3,
                base_delay: Duration::from_millis(1),
                retry_429: false,
                retry_5xx: false,
                retry_transport: true,
            },
            stream_idle_timeout: Duration::from_secs(1),
        },
        Arc::new(Auth {
            reject: reject_auth,
        }),
    )
}

#[tokio::test]
async fn each_physical_http_retry_reserves_and_third_sends_baseline() {
    let state = Arc::new(Mutex::new(State::default()));
    session(state.clone(), /*reject_auth*/ false)
        .stream_encoded_json_guarded(
            Method::POST,
            "responses",
            HeaderMap::new(),
            Some(EncodedJsonBody::encode(&json!({"input":[]})).unwrap()),
            |_| {},
            Some(Arc::new(Guard(state.clone()))),
        )
        .await
        .unwrap();
    let state = state.lock().unwrap();
    assert_eq!((state.reserved, state.sent, state.cancelled), (2, 2, 0));
    assert_eq!(
        state.requests,
        vec![
            json!({"input":[{"temporary":"card"}]}),
            json!({"input":[{"temporary":"card"}]}),
            json!({"input":[]})
        ]
    );
}

#[tokio::test]
async fn auth_failure_refunds_before_transport_and_sends_nothing() {
    let state = Arc::new(Mutex::new(State::default()));
    let result = session(state.clone(), /*reject_auth*/ true)
        .stream_encoded_json_guarded(
            Method::POST,
            "responses",
            HeaderMap::new(),
            Some(EncodedJsonBody::encode(&json!({"input":[]})).unwrap()),
            |_| {},
            Some(Arc::new(Guard(state.clone()))),
        )
        .await;
    assert!(result.is_err());
    let state = state.lock().unwrap();
    assert_eq!((state.reserved, state.sent, state.cancelled), (0, 0, 1));
    assert!(state.requests.is_empty());
}
