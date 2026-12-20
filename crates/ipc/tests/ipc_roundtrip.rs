use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use truongchat_ipc::{IpcClient, IpcEndpoint, IpcServer};
use truongchat_protocol::{
    DaemonEvent, DaemonRequest, DaemonResponse, GroupId, MAX_IPC_FRAME_BYTES, PROTOCOL_VERSION,
};

fn test_endpoint(tag: &str) -> IpcEndpoint {
    let dir = std::env::temp_dir().join(format!("tc-ipc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    IpcEndpoint::for_dir(&dir)
}

#[tokio::test]
async fn round_trip_concurrent_requests_and_event_broadcast() {
    let endpoint = test_endpoint("rt");
    let server = IpcServer::bind(endpoint.clone()).expect("bind server");
    let events = server.event_sender();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = endpoint.unix_path().unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "socket must be owner-only 0600");
    }

    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let in_flight_h = Arc::clone(&in_flight);
    let max_h = Arc::clone(&max_in_flight);

    let server_task = tokio::spawn(async move {
        server
            .serve(
                move |req| {
                    let in_flight = Arc::clone(&in_flight_h);
                    let max_in_flight = Arc::clone(&max_h);
                    async move {
                        let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(cur, Ordering::SeqCst);
                        match req {
                            DaemonRequest::Ping => {
                                tokio::time::sleep(Duration::from_millis(40)).await;
                                in_flight.fetch_sub(1, Ordering::SeqCst);
                                DaemonResponse::Pong {
                                    protocol_version: PROTOCOL_VERSION,
                                    timestamp_ms: 1234,
                                }
                            }
                            other => {
                                in_flight.fetch_sub(1, Ordering::SeqCst);
                                DaemonResponse::Error {
                                    code: "unsupported".into(),
                                    message: format!("{other:?}"),
                                }
                            }
                        }
                    }
                },
                shutdown_rx,
            )
            .await
            .expect("server exited cleanly");
    });

    let client_a = IpcClient::connect(endpoint.clone())
        .await
        .expect("client a");
    let client_b = IpcClient::connect(endpoint.clone())
        .await
        .expect("client b");
    let mut sub_a = client_a.subscribe_events();
    let mut sub_b = client_b.subscribe_events();

    // Give server event forwarders a brief moment to register.
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Issue 6 concurrent requests across client_a and verify concurrent execution.
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let c = client_a.clone();
        tasks.push(tokio::spawn(async move {
            c.request(DaemonRequest::Ping).await.expect("ping ok")
        }));
    }
    for task in tasks {
        let resp = task.await.unwrap();
        assert_eq!(
            resp,
            DaemonResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                timestamp_ms: 1234,
            }
        );
    }
    assert!(
        max_in_flight.load(Ordering::SeqCst) >= 2,
        "requests should execute concurrently"
    );

    // Broadcast a push event and ensure both clients receive it.
    let group_id = GroupId::new("g-test");
    let _ = events.send(DaemonEvent::GroupRemoved {
        group_id: group_id.clone(),
    });
    let evt_a = tokio::time::timeout(Duration::from_secs(2), sub_a.recv())
        .await
        .expect("sub_a timeout")
        .expect("sub_a event");
    let evt_b = tokio::time::timeout(Duration::from_secs(2), sub_b.recv())
        .await
        .expect("sub_b timeout")
        .expect("sub_b event");
    assert_eq!(
        evt_a,
        DaemonEvent::GroupRemoved {
            group_id: group_id.clone()
        }
    );
    assert_eq!(evt_b, DaemonEvent::GroupRemoved { group_id });

    client_a.close();
    client_b.close();
    let _ = shutdown_tx.send(true);
    let _ = server_task.await;
}

#[tokio::test]
async fn server_rejects_oversized_frame_header() {
    use interprocess::local_socket::tokio::Stream;
    use interprocess::local_socket::tokio::prelude::*;

    let endpoint = test_endpoint("oversized");
    let server = IpcServer::bind(endpoint.clone()).expect("bind server");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let server_task = tokio::spawn(async move {
        let _ = server
            .serve(|_| async { DaemonResponse::Ack }, shutdown_rx)
            .await;
    });

    let name = endpoint.to_fs_name().unwrap();
    let mut raw = Stream::connect(name).await.expect("connect raw");
    let bad_len = (MAX_IPC_FRAME_BYTES as u32 + 1).to_le_bytes();
    raw.write_all(&bad_len).await.unwrap();
    raw.flush().await.unwrap();

    // Server should close the connection promptly without crashing.
    let mut buf = [0u8; 16];
    use tokio::io::AsyncReadExt;
    let res = tokio::time::timeout(Duration::from_secs(2), raw.read(&mut buf))
        .await
        .expect("server did not hang");
    assert!(matches!(res, Ok(0) | Err(_)));

    // Server must still serve legitimate clients afterwards.
    let client = IpcClient::connect(endpoint).await.expect("healthy client");
    assert_eq!(
        client.request(DaemonRequest::Ping).await.unwrap(),
        DaemonResponse::Ack
    );

    client.close();
    let _ = shutdown_tx.send(true);
    let _ = server_task.await;
}
