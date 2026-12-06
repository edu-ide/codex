use super::*;
use crate::GuardedRequestBody;
use crate::RequestAttemptPermit;
use codex_client::EncodedJsonBody;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::net::TcpListener;

struct Guard(Arc<AtomicUsize>);
struct Permit;
impl RequestAttemptPermit for Permit {
    fn commit(&mut self) -> bool {
        true
    }
}
impl RequestBodyGuard for Guard {
    fn prepare(&self, baseline: &[u8]) -> Option<GuardedRequestBody> {
        let index = self.0.fetch_add(1, Ordering::SeqCst);
        if index >= 2 {
            return None;
        }
        let mut body: Value = serde_json::from_slice(baseline).unwrap();
        body["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"temporary":"card"}));
        Some(GuardedRequestBody {
            body: EncodedJsonBody::encode(&body).unwrap(),
            permit: Box::new(Permit),
        })
    }
}

#[tokio::test]
async fn physical_websocket_sends_are_guarded_and_cancelled_queue_entries_are_skipped() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut websocket = tokio_tungstenite::accept_async_with_config(socket, Some(websocket_config()))
            .await
            .unwrap();
        let mut requests = Vec::new();
        while requests.len() < 3 {
            if let Message::Text(text) = websocket.next().await.unwrap().unwrap() {
                requests.push(serde_json::from_str::<Value>(&text).unwrap());
            }
        }
        requests
    });
    let factory = HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);
    let connector = WebSocketConnector::new(&factory).unwrap();
    let (mut stream, _, _, _) = connect_websocket(
        Url::parse(&format!("ws://{address}/responses")).unwrap(),
        HeaderMap::new(),
        &connector,
        /*turn_state*/ None,
    )
    .await
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let guard: Arc<dyn RequestBodyGuard> = Arc::new(Guard(calls.clone()));
    let message = Message::Text(json!({"input":[]}).to_string().into());
    let (tx_result, rx_result) = oneshot::channel();
    drop(rx_result);
    stream
        .tx_command
        .send(WsCommand::Send {
            message: message.clone(),
            guard: Some(guard.clone()),
            tx_result,
        })
        .await
        .unwrap();
    for _ in 0..3 {
        stream
            .send_guarded(message.clone(), Some(guard.clone()))
            .await
            .unwrap();
    }
    let requests = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "cancelled queue entry must not reserve"
    );
    assert_eq!(
        requests,
        vec![
            json!({"input":[{"temporary":"card"}]}),
            json!({"input":[{"temporary":"card"}]}),
            json!({"input":[]})
        ]
    );
}
