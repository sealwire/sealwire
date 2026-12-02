#![cfg(unix)]

use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures_util::StreamExt;
use relay_broker::join_ticket::{JoinTicketClaims, JoinTicketKey};
use tokio_tungstenite::connect_async;

const SECRET: &str = "test-only-5d1e0c7a94b2463f8e1b07c6a3d9f215";
const SOCKETS: usize = 100;

struct BrokerProcess(Child);

impl Drop for BrokerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn resident_kib(pid: u32) -> u64 {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .expect("ps runs");
    String::from_utf8(output.stdout)
        .expect("ps prints text")
        .trim()
        .parse()
        .expect("ps prints the resident size in KiB")
}

async fn open_idle_surfaces(
    address: std::net::SocketAddr,
    key: &JoinTicketKey,
    rooms: std::ops::Range<usize>,
) -> Vec<impl Sized> {
    let mut sockets = Vec::new();
    for room in rooms {
        let ticket = key
            .mint(&JoinTicketClaims::device_surface_join(
                &format!("room-{room}"),
                &format!("device-{room}"),
                None,
            ))
            .expect("ticket mints");
        let (mut socket, _) = connect_async(format!(
            "ws://{address}/ws/room-{room}?role=surface&join_ticket={ticket}"
        ))
        .await
        .expect("surface connects");
        tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("broker welcomes the surface")
            .expect("socket stays open")
            .expect("welcome frame");
        sockets.push(socket);
    }
    sockets
}

// Phones and browsers sit on a broker socket for hours. tungstenite 0.29 defaults to a
// 128 KiB read buffer per socket, zero-filled on first read; 0.24 used 4 KiB.
#[tokio::test]
async fn an_idle_surface_socket_costs_the_broker_little_memory() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let broker = BrokerProcess(
        Command::new(env!("CARGO_BIN_EXE_relay-broker"))
            .env_clear()
            .env("BIND_HOST", "127.0.0.1")
            .env("PORT", address.port().to_string())
            .env("RELAY_BROKER_AUTH_MODE", "self_hosted")
            .env("RELAY_BROKER_TICKET_SECRET", SECRET)
            .env("RELAY_BROKER_MAX_CONNECTIONS_PER_IP", "1024")
            .env("RELAY_BROKER_MAX_TOTAL_CONNECTIONS", "1024")
            .env("RUST_LOG", "relay_broker=error")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = relay_http::client::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while client
            .get(format!("http://{address}/api/health"))
            .send()
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("broker starts");

    let key = JoinTicketKey::from_secret(SECRET).unwrap();
    let _warm = open_idle_surfaces(address, &key, 0..20).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = resident_kib(broker.0.id());
    let _idle = open_idle_surfaces(address, &key, 20..20 + SOCKETS).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let per_socket = (resident_kib(broker.0.id()).saturating_sub(before)) / SOCKETS as u64;

    assert!(
        per_socket < 48,
        "each idle surface socket made the broker resident set grow by {per_socket} KiB"
    );
}
