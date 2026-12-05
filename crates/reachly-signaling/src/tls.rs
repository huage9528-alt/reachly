//! `wss://` 的 rustls 配置：显式选定 provider，并复用系统信任库。
//!
//! # 为什么需要这个模块
//!
//! `tokio-tungstenite` 以 `default-features = false` 引入 rustls，只开 `std`；
//! 它自己的 `None` connector 路径用 [`rustls::ClientConfig::builder()`]，后者要靠
//! **进程级** `CryptoProvider` 的自动检测。单独构建 `reachly-signaling`（probe 就是）
//! 时 rustls 既没有 `ring` 也没有 `aws-lc-rs` feature，自动检测失败并 panic：
//!
//! ```text
//! Could not automatically determine the process-level CryptoProvider from Rustls crate features.
//! ```
//!
//! workspace 里 `rtc` 的 `crypto-ring` 会顺手打开 rustls 的 `ring` feature，所以两个
//! bin 恰好不触发这个 panic——这种「碰巧能跑」正是要消除的：本 crate 直接把
//! `rustls` 的 `ring` 声明成直接依赖，provider 不再依赖别的 crate 的 feature 选择。
//!
//! 两条保险都上：
//! - [`install_default_provider`] 把 `ring` 安装为进程级 provider，只装一次；
//! - [`client_config_with_roots`] 用 `builder_with_provider` 构建配置，即使安装被
//!   别的 provider 抢先也不依赖自动检测。
//!
//! 根证书直接从 Windows 证书存储读取（`rustls-native-certs`），与原来的
//! `rustls-tls-native-roots` 是同一份信任库；不 pin 证书、不做 TOFU。

use std::sync::{Arc, Once};

use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use tokio_tungstenite::Connector;

use crate::error::ClientError;

/// 进程级 provider 只安装一次；`Once` 保证并发调用也只执行一次。
static INSTALL_PROVIDER: Once = Once::new();

/// 用 `aws-lc-rs` 作为 rustls provider。
///
/// 原因不是「更新更好」，而是 **`ring` 不支持后量子密钥交换**：部分网络只放行
/// `X25519MLKEM768` 的 ClientHello，经典 X25519/P-256 一律被重置（同机 openssl
/// 用 `-groups X25519MLKEM768` 能连、用 `-groups X25519` 被重置，可复现）。
/// `aws-lc-rs` 是 rustls 目前唯一能用后量子组的 provider。
///
/// workspace 的 `rtc`/`webrtc` 仍按 `crypto-ring` 编译；两个 provider 同时存在于
/// 二进制里时 rustls 拒绝自动检测，所以这里显式安装并显式传入（见
/// [`client_config_with_roots`]）。
fn provider() -> CryptoProvider {
    aws_lc_rs::default_provider()
}

/// 把 `aws-lc-rs` 安装为进程级 rustls provider（幂等）。
///
/// 已经安装过 provider 时静默保留现有选择：连接时 [`client_config_with_roots`] 用的是
/// 自己的 `builder_with_provider`，不会因为这里被抢先而失效。安装失败只有「已经装过」
/// 一种可能，不是错误。
pub fn install_default_provider() {
    INSTALL_PROVIDER.call_once(|| {
        if provider().install_default().is_err() {
            tracing::debug!("a rustls CryptoProvider was already installed; keeping it");
        }
    });
}

/// 用给定的根证书构建客户端配置，显式指定 `aws-lc-rs` provider。
///
/// `with_safe_default_protocol_versions` 让 rustls 选它认为安全的协议版本组合；
/// 本 crate 不限制 TLS 版本，也不 pin 证书。
pub fn client_config_with_roots(roots: RootCertStore) -> Result<Arc<ClientConfig>, ClientError> {
    let provider = Arc::new(provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| {
            ClientError::TlsConfig(format!("selecting TLS protocol versions failed: {error}"))
        })?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// 从系统信任库 + 打包根证书构建根证书集合。
///
/// 只用系统存储是不够的：Windows 常常缺 Let's Encrypt 的新层级（ISRG Root X2 /
/// Root YE），结果是 rustls 拒绝合法证书，而错误表现为握手中途被对端重置
/// （`os error 10054`），很难定位。这里在系统库之外再并入 Mozilla 打包根证书
/// （`webpki-roots`），两种来源取并集。
///
/// 部分证书加载失败不算致命（与 tokio-tungstenite 的行为一致），但一个可用根证书都没有
/// 时必须报错：继续连 `wss://` 只会得到一个更难定位的握手失败。
pub fn native_roots() -> Result<RootCertStore, ClientError> {
    let mut roots = roots_from_native(rustls_native_certs::load_native_certs())?;
    let native = roots.len();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    tracing::debug!(
        native,
        bundled = roots.len() - native,
        "root store ready (native + bundled webpki roots)"
    );
    Ok(roots)
}

/// [`native_roots`] 的纯函数部分，便于测试「没有根证书」时的类型化错误。
fn roots_from_native(
    result: rustls_native_certs::CertificateResult,
) -> Result<RootCertStore, ClientError> {
    if !result.errors.is_empty() {
        tracing::debug!(
            errors = ?result.errors,
            "some native root certificates could not be loaded"
        );
    }
    if result.certs.is_empty() {
        return Err(ClientError::TlsConfig(format!(
            "no native root certificates found ({} load error(s))",
            result.errors.len()
        )));
    }

    let total = result.certs.len();
    let mut roots = RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(result.certs);
    if added == 0 {
        return Err(ClientError::TlsConfig(format!(
            "none of the {total} native root certificate(s) could be parsed"
        )));
    }
    tracing::debug!(added, ignored, total, "loaded native root certificates");
    Ok(roots)
}

/// `wss://` 连接用的 connector：系统信任库 + 显式 `ring` provider。
///
/// 每次调用都会重新读一次系统证书存储并构建配置；调用方只在建立连接时用一次，
/// 不需要缓存。重复调用是安全的（provider 只安装一次）。
pub fn connector() -> Result<Connector, ClientError> {
    install_default_provider();
    Ok(Connector::Rustls(
        client_config_with_roots(native_roots()?)?,
    ))
}

/// 进程级 provider 是否已经安装，供测试与诊断使用。
#[cfg(test)]
fn has_default_provider() -> bool {
    CryptoProvider::get_default().is_some()
}

#[cfg(test)]
mod tests {
    use std::io;

    use futures_util::{SinkExt, StreamExt};
    use rcgen::{CertifiedKey, generate_simple_self_signed};
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::{accept_async, connect_async_tls_with_config};

    use super::*;

    /// 生成本地自签证书；SAN 是 IP，测试用 `wss://127.0.0.1:<port>` 连接。
    fn self_signed() -> (CertificateDer<'static>, PrivatePkcs8KeyDer<'static>) {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["127.0.0.1".to_string()])
                .expect("generate a self-signed certificate");
        (
            cert.der().clone(),
            PrivatePkcs8KeyDer::from(signing_key.serialize_der()),
        )
    }

    /// 起一个只接受一次连接的 tokio-rustls WebSocket 服务器。
    async fn spawn_tls_websocket_server(
        cert: CertificateDer<'static>,
        key: PrivatePkcs8KeyDer<'static>,
    ) -> io::Result<u16> {
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()
            .expect("select server TLS versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert], key.into())
            .expect("install the test certificate");

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept one TCP connection");
            let tls = TlsAcceptor::from(Arc::new(server_config))
                .accept(tcp)
                .await
                .expect("complete the TLS handshake");
            let mut socket = accept_async(tls)
                .await
                .expect("complete the WebSocket handshake");
            socket
                .send(Message::Text("ok".into()))
                .await
                .expect("send the test message");
        });
        Ok(port)
    }

    /// 修复前的 `ClientConfig::builder()` 会在这里 panic：rustls 没有可自动选择的
    /// provider。两次构建也验证 provider 安装是幂等的。
    #[test]
    fn connector_can_be_built_twice() {
        install_default_provider();
        install_default_provider();
        assert!(
            has_default_provider(),
            "the ring provider must be installed"
        );

        let first = connector().expect("build the first wss connector");
        let second = connector().expect("build the second wss connector");
        assert!(matches!(first, Connector::Rustls(_)));
        assert!(matches!(second, Connector::Rustls(_)));
    }

    /// 完整走一遍 `connect_async_tls_with_config(..., Some(Connector::Rustls(...)))`：
    /// 自签证书只进自定义 `RootCertStore`，证明配置确实生效且不依赖系统根证书。
    #[tokio::test]
    async fn tls_websocket_handshake_trusts_a_custom_root() {
        install_default_provider();
        let (cert, key) = self_signed();
        let mut roots = RootCertStore::empty();
        roots
            .add(cert.clone())
            .expect("add the self-signed certificate to the test root store");

        let port = spawn_tls_websocket_server(cert, key)
            .await
            .expect("start the local TLS server");
        let config = client_config_with_roots(roots).expect("build the test client config");
        let url = format!("wss://127.0.0.1:{port}/ws");

        let (mut socket, _) =
            connect_async_tls_with_config(url, None, false, Some(Connector::Rustls(config)))
                .await
                .expect("connect to the local TLS server");
        let message = socket
            .next()
            .await
            .expect("read one message")
            .expect("the message is not an error");
        assert_eq!(message, Message::Text("ok".into()));
    }

    /// 系统信任库不可用时必须是 `ClientError::TlsConfig`，而不是 panic 或裸字符串。
    #[test]
    fn missing_native_roots_is_a_typed_configuration_error() {
        let error = roots_from_native(rustls_native_certs::CertificateResult::default())
            .expect_err("an empty certificate store cannot build a client config");
        assert!(matches!(error, ClientError::TlsConfig(_)));
        assert!(error.to_string().contains("no native root certificates"));
    }

    /// 无法解析的证书不能悄悄得到一个空信任库。
    #[test]
    fn unparsable_native_roots_is_a_typed_configuration_error() {
        let mut result = rustls_native_certs::CertificateResult::default();
        result.certs.push(CertificateDer::from(vec![0xde, 0xad]));
        let error = roots_from_native(result).expect_err("garbage is not a certificate");
        assert!(matches!(error, ClientError::TlsConfig(_)));
        assert!(error.to_string().contains("could be parsed"));
    }
}
