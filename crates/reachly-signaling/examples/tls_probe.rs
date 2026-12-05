//! 诊断用：打印 rustls 连接目标主机 443 的真实错误，而不是被映射成 10054 的 IO 错误。
//!
//! 用法：`cargo run -p reachly-signaling --example tls_probe -- ws.wehuag.top`

use std::time::Duration;

use tokio::net::TcpStream;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ws.wehuag.top".to_string());
    let port = std::env::args().nth(2).unwrap_or_else(|| "443".to_string());
    let addr = format!("{host}:{port}");

    let roots = reachly_signaling::tls::native_roots()?;
    println!("root store: {} anchors", roots.len());
    let config = reachly_signaling::tls::client_config_with_roots(roots)?;
    let server_name = host.clone().try_into()?;

    let tcp = match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&addr)).await {
        Ok(Ok(stream)) => {
            println!("tcp connected to {addr}");
            stream
        }
        Ok(Err(error)) => {
            println!("tcp connect failed: {error}");
            return Ok(());
        }
        Err(_) => {
            println!("tcp connect timed out");
            return Ok(());
        }
    };

    let connector = tokio_rustls::TlsConnector::from(config);
    match tokio::time::timeout(Duration::from_secs(15), connector.connect(server_name, tcp)).await {
        Ok(Ok(stream)) => {
            let (_, session) = stream.get_ref();
            println!(
                "TLS OK: {:?} {:?}",
                session.protocol_version(),
                session.negotiated_cipher_suite()
            );
        }
        Ok(Err(error)) => println!("TLS ERROR: {error:?}\n  display: {error}"),
        Err(_) => println!("TLS handshake timed out"),
    }
    Ok(())
}
