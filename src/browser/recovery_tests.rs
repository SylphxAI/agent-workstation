use super::*;
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn renderer_crash_recovers_same_target_without_replaying_action() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut operations = Vec::new();
        let mut clients = tokio::task::JoinSet::new();
        for connection in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            clients.spawn(async move {
                let mut operations = Vec::new();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                while let Some(Ok(Message::Text(text))) = socket.next().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let method = request["method"].as_str().unwrap();
                    operations.push(method.to_owned());
                    let result = match method {
                        "Target.getTargets" => json!({"targetInfos":[{"type":"page","targetId":"page"}]}),
                        "Target.attachToTarget" => {
                            assert_eq!(request["params"]["targetId"], "page");
                            json!({"sessionId":"page_session"})
                        }
                        "Runtime.evaluate" if connection == 0 => {
                            let crash = json!({"method":"Target.targetCrashed", "params":{"targetId":"page"}});
                            socket.send(Message::Text(crash.to_string().into())).await.unwrap();
                            continue;
                        }
                        "Runtime.evaluate" => json!({"result":{"value":42}}),
                        _ => json!({}),
                    };
                    socket.send(Message::Text(json!({"id":request["id"],"result":result}).to_string().into())).await.unwrap();
                }
                operations
            });
        }
        while let Some(result) = clients.join_next().await {
            operations.extend(result.unwrap());
        }
        operations
    });
    let mut web = Web::connect(&endpoint).await.unwrap();
    assert!(matches!(
        web.eval("first action").await,
        Err(Error::Process(_))
    ));
    assert_eq!(web.cdp_reconnects, 1);
    assert_eq!(web.eval("independent action").await.unwrap(), json!(42));
    drop(web);
    let operations = server.await.unwrap();
    assert_eq!(
        operations
            .iter()
            .filter(|s| *s == "Runtime.evaluate")
            .count(),
        2
    );
    assert_eq!(operations.iter().filter(|s| *s == "Page.reload").count(), 1);
}

#[test]
fn gpu_backend_uses_fixed_labels_not_driver_strings() {
    for (renderer, backend) in [
        (
            "ANGLE (Google, Vulkan 1.3.0 SwiftShader Device)",
            "swiftshader",
        ),
        ("ANGLE (Mesa Vulkan llvmpipe)", "lavapipe"),
        ("llvmpipe (LLVM)", "llvmpipe"),
        ("Vulkan Intel", "hardware"),
        ("", "unknown"),
    ] {
        let m = gpu_metrics(&json!({"gpu":{
            "auxAttributes":{"glRenderer":renderer},
            "featureStatus":{"webgl2":"enabled", "webgpu":"disabled_software"}
        }}));
        assert_eq!(m.renderer_backend, Some(backend));
        assert_eq!(m.webgpu_status, Some("software"));
    }
}
