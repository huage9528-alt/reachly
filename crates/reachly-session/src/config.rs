//! 会话层配置：每一步握手的超时预算与 ICE 服务器选择。
//!
//! 每个等待对端消息的步骤用 [`SessionConfig::handshake_timeout`]，等媒体连接真正
//! Connected 用更宽的 [`SessionConfig::connect_timeout`]。受控端「等一台上线的控端」
//! 属于待机，不设上限，不受这里的约束。
//!
//! # 服务器 URL 是运维配置，不是线上数据
//!
//! [`SessionConfig::stun_urls`] / [`SessionConfig::turn_urls`] 由部署者写进本机配置，
//! 从不经过信令服务器。信令服务的 `TurnCredentials` 消息**只**携带短期用户名与密码
//! （见 [`reachly_protocol::messages::TurnCredentials`]），URL 仍然取自这里。这样服务端
//! 换 coturn 地址时不需要改动协议，客户端也不能被一条伪造的凭据消息引向任意中继。

use std::time::Duration;

use reachly_protocol::messages::TurnCredentials;
use reachly_signaling::ReconnectPolicy;
use reachly_transport::IceServerConfig;

use crate::restart::IceRestartPolicy;

/// TURN 凭据等待的上限；与握手预算取小值（见 [`SessionConfig::turn_credentials_timeout`]）。
///
/// 信令服务在 `AuthResult{ok:true}` 之后立刻下发凭据，正常情况下等待是微秒级的；
/// 这个上限只用来兜住「服务端没配置 TURN」或凭据消息丢失的情况，避免握手被无限拖住。
const TURN_CREDENTIALS_TIMEOUT: Duration = Duration::from_millis(500);

/// 是否允许 / 强制使用 TURN 中继。
///
/// `Direct` 只用 host / STUN 候选；`AllowRelay` 在配置了 `turn_urls` 且拿到凭据时
/// 额外加入 TURN 服务器；`Relay` 只收集中继候选，强制媒体经过 TURN。选择只影响本端
/// ICE server 列表与候选收集策略，不改变协议。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IcePolicy {
    /// 只走直连（host / STUN）；即使配了 TURN 也不用。
    #[default]
    Direct,
    /// 允许中继：TURN URL 已配置且凭据可用时把 TURN 加进 ICE server 列表。
    AllowRelay,
    /// 强制中继：只收集 TURN relay 候选。没有 TURN URL 或没拿到凭据时连接必然失败，
    /// 不会悄悄退回直连——验收「中继路径」时这一点很重要。
    Relay,
}

impl IcePolicy {
    /// 稳定的策略名，用于启动日志（不含任何凭据）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::AllowRelay => "allow-relay",
            Self::Relay => "relay",
        }
    }

    /// 调用方没有显式选择策略时的默认值：配了 TURN URL 就允许中继，否则只直连。
    ///
    /// [`SessionConfig::with_ice_urls`] 用它把「配置了 TURN 却忘记打开策略」的常见错误
    /// 消灭掉；直接构造结构体时调用方仍可显式覆盖。
    pub fn default_for(turn_urls: &[String]) -> Self {
        if turn_urls.is_empty() {
            Self::Direct
        } else {
            Self::AllowRelay
        }
    }
}

/// 建连时交给媒体后端的 ICE 选择结果。
///
/// 由 [`SessionConfig::ice_config`] 根据运维 URL、策略与本次会话拿到的凭据算出来；
/// 媒体后端只照着它建 PeerConnection，不再自己读配置。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IceConfig {
    /// 本端 ICE server 列表；STUN 条目可无凭据，TURN 条目带本次会话的短期凭据。
    pub servers: Vec<IceServerConfig>,
    /// 产生这个配置的策略，供媒体层记录与测试断言。
    pub policy: IcePolicy,
}

/// 会话层配置：超时预算与 ICE 服务器。
///
/// `stun_urls` / `turn_urls` 是**运维配置**，不是线上数据；见模块文档。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    /// 握手中每一步等对端消息的上限。
    pub handshake_timeout: Duration,
    /// 媒体连接从 SDP 交换完成到 `Connected` 的上限。
    pub connect_timeout: Duration,
    /// 密码被拒后到接受下一个连接之间的冷却；`0` 表示不等待。
    pub rejection_delay: Duration,
    /// STUN 服务器 URL，例如 `stun:stun.example.com:3478`；每个 URL 生成一个
    /// 无凭据的 [`IceServerConfig`]。
    pub stun_urls: Vec<String>,
    /// TURN 服务器 URL，例如 `turn:turn.example.com:3478?transport=udp`。
    ///
    /// 这些 URL 与信令服务下发的短期凭据组合成一条 TURN ICE server；凭据消息本身
    /// 不含 URL，所以对端无法把本端引向别的服务器。
    pub turn_urls: Vec<String>,
    /// 是否允许 TURN 中继；见 [`IcePolicy`]。
    pub ice_policy: IcePolicy,
    /// 信令断线后的重连节奏与重试次数（见 [`ReconnectPolicy`]）。
    pub reconnect: ReconnectPolicy,
    /// ICE restart 的宽限期、最小间隔与超时（见 [`IceRestartPolicy`]）。
    pub ice_restart: IceRestartPolicy,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(15),
            rejection_delay: Duration::ZERO,
            stun_urls: Vec::new(),
            turn_urls: Vec::new(),
            // 默认没有 TURN URL，因此只直连；与 `IcePolicy::default_for` 一致。
            ice_policy: IcePolicy::Direct,
            reconnect: ReconnectPolicy::default(),
            ice_restart: IceRestartPolicy::default(),
        }
    }
}

impl SessionConfig {
    /// 用 ICE URL 构造配置，并按「配了 TURN 就允许中继」推出默认策略。
    ///
    /// 其余字段取 [`Self::default`]；调用方仍可随后显式覆盖 `ice_policy`。
    pub fn with_ice_urls(stun_urls: Vec<String>, turn_urls: Vec<String>) -> Self {
        let ice_policy = IcePolicy::default_for(&turn_urls);
        Self {
            stun_urls,
            turn_urls,
            ice_policy,
            ..Self::default()
        }
    }

    /// 本次会话等 TURN 凭据的预算：`min(handshake_timeout, 500 ms)`。
    ///
    /// 只有配置了 `turn_urls` 时门面才会等待；没配 TURN 的部署不会为此多花一毫秒。
    pub fn turn_credentials_timeout(&self) -> Duration {
        self.handshake_timeout.min(TURN_CREDENTIALS_TIMEOUT)
    }

    /// 算出本次建连要交给媒体后端的 ICE server 列表。
    ///
    /// 规则：
    /// - `stun_urls` 永远逐条转成无凭据条目；
    /// - 只有在 [`IcePolicy::AllowRelay`]、配置了 `turn_urls`、且拿到了本次会话的凭据
    ///   时才追加一条带凭据的 TURN 条目；
    /// - 凭据缺失（等待超时）时退回 host/STUN-only，绝不把半个 TURN 条目交给 ICE。
    ///
    /// 凭据**只**用来填 `username` / `credential`；URL 永远来自本配置。
    pub fn ice_config(&self, credentials: Option<&TurnCredentials>) -> IceConfig {
        let mut servers = Vec::with_capacity(self.stun_urls.len() + 1);
        for url in &self.stun_urls {
            servers.push(IceServerConfig::from(url.clone()));
        }

        let relay_allowed = matches!(self.ice_policy, IcePolicy::AllowRelay | IcePolicy::Relay);
        if relay_allowed
            && !self.turn_urls.is_empty()
            && let Some(credentials) = credentials
        {
            servers.push(IceServerConfig {
                urls: self.turn_urls.clone(),
                username: Some(credentials.username.clone()),
                credential: Some(credentials.password.clone()),
            });
        }

        IceConfig {
            servers,
            policy: self.ice_policy,
        }
    }
}

#[cfg(test)]
mod tests {
    use reachly_protocol::messages::TurnCredentials;

    use super::{IcePolicy, SessionConfig};
    use std::time::Duration;

    #[test]
    fn the_default_rejection_delay_is_zero() {
        assert_eq!(SessionConfig::default().rejection_delay, Duration::ZERO);
    }

    fn credentials() -> TurnCredentials {
        TurnCredentials {
            username: "600:sess-1:agent".to_owned(),
            password: "secret-token".to_owned(),
            ttl_seconds: 600,
        }
    }

    #[test]
    fn the_default_config_is_direct_and_wait_free() {
        let config = SessionConfig::default();
        assert_eq!(config.ice_policy, IcePolicy::Direct);
        assert!(config.stun_urls.is_empty());
        assert!(config.turn_urls.is_empty());
        assert_eq!(
            config.ice_config(Some(&credentials())),
            super::IceConfig {
                servers: Vec::new(),
                policy: IcePolicy::Direct,
            },
            "no urls means no ICE servers, even if credentials somehow arrive"
        );
    }

    #[test]
    fn configuring_turn_urls_defaults_to_allow_relay() {
        let config = SessionConfig::with_ice_urls(
            vec!["stun:stun.example.com:3478".to_owned()],
            vec!["turn:turn.example.com:3478".to_owned()],
        );
        assert_eq!(config.ice_policy, IcePolicy::AllowRelay);

        let without_turn =
            SessionConfig::with_ice_urls(vec!["stun:stun.example.com:3478".to_owned()], Vec::new());
        assert_eq!(without_turn.ice_policy, IcePolicy::Direct);
    }

    #[test]
    fn allow_relay_with_credentials_adds_one_turn_server() {
        let config = SessionConfig::with_ice_urls(
            vec!["stun:stun.example.com:3478".to_owned()],
            vec![
                "turn:turn.example.com:3478?transport=udp".to_owned(),
                "turns:turn.example.com:5349".to_owned(),
            ],
        );
        let ice = config.ice_config(Some(&credentials()));

        assert_eq!(ice.policy, IcePolicy::AllowRelay);
        assert_eq!(
            ice.servers.len(),
            2,
            "one STUN entry plus one merged TURN entry"
        );
        assert_eq!(ice.servers[0].urls, vec!["stun:stun.example.com:3478"]);
        assert_eq!(ice.servers[0].username, None);
        assert_eq!(ice.servers[0].credential, None);
        assert_eq!(ice.servers[1].urls, config.turn_urls);
        assert_eq!(ice.servers[1].username.as_deref(), Some("600:sess-1:agent"));
        assert_eq!(ice.servers[1].credential.as_deref(), Some("secret-token"));
    }

    #[test]
    fn a_missing_credential_falls_back_to_host_and_stun_only() {
        let config = SessionConfig::with_ice_urls(
            vec!["stun:stun.example.com:3478".to_owned()],
            vec!["turn:turn.example.com:3478".to_owned()],
        );
        let ice = config.ice_config(None);

        assert_eq!(
            ice.servers.len(),
            1,
            "a TURN server without credentials must not be offered to ICE"
        );
        assert_eq!(ice.servers[0].urls, vec!["stun:stun.example.com:3478"]);
        assert_eq!(ice.policy, IcePolicy::AllowRelay);
    }

    #[test]
    fn direct_policy_ignores_turn_urls_and_credentials() {
        let config = SessionConfig {
            ice_policy: IcePolicy::Direct,
            ..SessionConfig::with_ice_urls(
                vec!["stun:stun.example.com:3478".to_owned()],
                vec!["turn:turn.example.com:3478".to_owned()],
            )
        };
        let ice = config.ice_config(Some(&credentials()));

        assert_eq!(ice.policy, IcePolicy::Direct);
        assert_eq!(
            ice.servers.len(),
            1,
            "Direct must not add a TURN entry even with usable credentials"
        );
        assert_eq!(ice.servers[0].urls, vec!["stun:stun.example.com:3478"]);
    }

    #[test]
    fn the_credential_wait_is_capped_at_the_handshake_budget() {
        let config = SessionConfig {
            handshake_timeout: Duration::from_secs(5),
            ..SessionConfig::default()
        };
        assert_eq!(
            config.turn_credentials_timeout(),
            Duration::from_millis(500)
        );

        let tight = SessionConfig {
            handshake_timeout: Duration::from_millis(80),
            ..SessionConfig::default()
        };
        assert_eq!(
            tight.turn_credentials_timeout(),
            Duration::from_millis(80),
            "a tighter handshake budget must also tighten the credential wait"
        );
    }
}
