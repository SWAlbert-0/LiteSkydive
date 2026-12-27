//! In-memory Realtime peer. No ports, credentials, desktop input or real audio.
use super::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{duplex, DuplexStream};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{client::IntoClientRequest, Message},
};

type Peer = WebSocketStream<DuplexStream>;
type Client = WebSocketStream<MaybeTlsStream<DuplexStream>>;

async fn pair() -> (Client, Peer) {
    let (local, remote) = duplex(8192);
    let req = "ws://offline.invalid/api-ws/v1/realtime?model=fixture"
        .into_client_request()
        .unwrap();
    let (client, server) = tokio::join!(
        open(req, None, |addr| async move {
            assert_eq!(addr, "offline.invalid:80");
            Ok(local)
        }),
        accept_async(remote)
    );
    (client.unwrap(), server.unwrap())
}

fn update() -> Value {
    json!({"type":"session.update","event_id":"fixture","session":{"modalities":["text"]}})
}

fn event(value: Value) -> Message {
    Message::Text(value.to_string().into())
}

async fn read_json<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> Value {
    let msg = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

#[tokio::test]
async fn delayed_ack_ping_and_two_turns_on_one_connection() {
    let (mut client, mut peer) = pair().await;
    let run = async {
        start_session(&mut client, &update(), Duration::from_secs(5))
            .await
            .unwrap();
        for turn in 1..=2 {
            client
                .send(event(json!({"type":"response.create","event_id":turn})))
                .await
                .unwrap();
            let delta = read_json(&mut client).await;
            assert_eq!(delta["type"], "response.text.delta");
            assert_eq!(delta["delta"], format!("offline-{turn}"));
            let done = read_json(&mut client).await;
            assert_eq!(done["type"], "response.done");
            assert_eq!(done["response"]["id"], turn);
        }
    };
    let server = async {
        peer.send(event(json!({"type":"session.created"})))
            .await
            .unwrap();
        assert_eq!(read_json(&mut peer).await, update());
        peer.send(event(json!({"type":"notice","note":"session.updated"})))
            .await
            .unwrap();
        peer.send(Message::Ping(vec![7].into())).await.unwrap();
        let pong = timeout(Duration::from_secs(2), peer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(pong, Message::Pong(vec![7].into()));
        // Previous implementations treated an idle interval of 500–800 ms as success.
        assert!(timeout(Duration::from_millis(900), peer.next())
            .await
            .is_err());
        peer.send(event(json!({"type":"session.updated"})))
            .await
            .unwrap();
        for turn in 1..=2 {
            assert_eq!(
                read_json(&mut peer).await,
                json!({"type":"response.create","event_id":turn})
            );
            for reply in [
                json!({"type":"response.text.delta","delta":format!("offline-{turn}")}),
                json!({"type":"response.done","response":{"id":turn,"status":"completed"}}),
            ] {
                peer.send(event(reply)).await.unwrap();
            }
        }
    };
    tokio::join!(run, server);
}

#[tokio::test]
async fn early_error_is_not_discarded_or_echoed() {
    let (mut client, mut peer) = pair().await;
    peer.send(event(
        json!({"type":"error","error":{"message":"private-fixture-marker"}}),
    ))
    .await
    .unwrap();
    let err = start_session(&mut client, &update(), Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(err.contains("拒绝") && !err.contains("private-fixture-marker"));
}

#[tokio::test]
async fn malformed_ack_or_close_cannot_start_a_session() {
    for (frame, expected) in [
        (Message::Text("{".into()), "JSON"),
        (event(json!({"message":"session.updated"})), "事件类型"),
        (Message::Close(None), "关闭"),
    ] {
        let (mut client, mut peer) = pair().await;
        peer.send(frame).await.unwrap();
        let err = start_session(&mut client, &update(), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
}

#[tokio::test]
async fn abrupt_disconnect_during_initialization_is_terminal() {
    let (mut client, mut peer) = pair().await;
    let update = update();
    let remote = async move {
        assert_eq!(read_json(&mut peer).await["type"], "session.update");
        drop(peer);
    };
    let (result, _) = tokio::join!(
        start_session(&mut client, &update, Duration::from_secs(2)),
        remote
    );
    assert!(result.unwrap_err().contains("连接异常"));
}

#[tokio::test]
async fn unrelated_events_do_not_reset_the_deadline() {
    let (mut client, mut peer) = pair().await;
    let update = update();
    let remote = async {
        for _ in 0..40 {
            peer.send(event(json!({"type":"rate_limits.updated"})))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        result=start_session(&mut client,&update,Duration::from_millis(100))=>{
            assert!(result.unwrap_err().contains("超时"));
        }
        _=remote=>panic!("ack deadline was extended by unrelated frames"),
    }
}
