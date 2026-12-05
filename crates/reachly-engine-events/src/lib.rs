//! 外壳 ↔ 引擎的单行事件词汇（M6 spec §6.2）。
//!
//! 格式：`evt <name>[ key=value]*`，单空格分隔，值不得含空格。
//! 例：`evt ready id=482193776 password=73912054`。
//!
//! 本 crate 只做纯字符串编解码：零依赖，不含平台、网络或 protobuf 类型。
//! 解析对任何输入都返回 `Option`，绝不 panic；畸形行（未知事件名、缺字段、
//! 重复字段、多余字段、空值、值含空格）一律返回 `None`。

use std::fmt;

/// 引擎会话结束的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// 外壳或用户主动停止。
    LocalStop,
    /// 对端关闭了会话。
    PeerClosed,
    /// 传输层断开。
    Transport,
    /// 进程按退出流程关闭。
    Shutdown,
}

impl EndReason {
    /// 编码为行内的 `reason=` 值。
    fn text(self) -> &'static str {
        match self {
            Self::LocalStop => "local_stop",
            Self::PeerClosed => "peer_closed",
            Self::Transport => "transport",
            Self::Shutdown => "shutdown",
        }
    }

    /// 从 `reason=` 值解析；未知值返回 `None`。
    fn parse(text: &str) -> Option<Self> {
        match text {
            "local_stop" => Some(Self::LocalStop),
            "peer_closed" => Some(Self::PeerClosed),
            "transport" => Some(Self::Transport),
            "shutdown" => Some(Self::Shutdown),
            _ => None,
        }
    }
}

/// `evt fatal` 携带的错误类别；界面文案由外壳映射。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// 信令层失败。
    Signaling,
    /// 密码或身份认证失败。
    Auth,
    /// 对端离线。
    Offline,
    /// 显示器相关失败。
    Display,
    /// 采集失败。
    Capture,
    /// 编码失败。
    Encoder,
    /// 传输层失败。
    Transport,
    /// 配置无效。
    Config,
    /// 其他内部错误。
    Internal,
}

impl ErrorCode {
    /// 编码为行内的 `code=` 值。
    fn text(self) -> &'static str {
        match self {
            Self::Signaling => "signaling",
            Self::Auth => "auth",
            Self::Offline => "offline",
            Self::Display => "display",
            Self::Capture => "capture",
            Self::Encoder => "encoder",
            Self::Transport => "transport",
            Self::Config => "config",
            Self::Internal => "internal",
        }
    }

    /// 从 `code=` 值解析；未知值返回 `None`。
    fn parse(text: &str) -> Option<Self> {
        match text {
            "signaling" => Some(Self::Signaling),
            "auth" => Some(Self::Auth),
            "offline" => Some(Self::Offline),
            "display" => Some(Self::Display),
            "capture" => Some(Self::Capture),
            "encoder" => Some(Self::Encoder),
            "transport" => Some(Self::Transport),
            "config" => Some(Self::Config),
            "internal" => Some(Self::Internal),
            _ => None,
        }
    }
}

/// 引擎写到 stdout、外壳读取的一条事件。
#[derive(Clone, PartialEq, Eq)]
pub enum EngineEvent {
    /// 被控端就绪，携带本次进程生命周期的连接 ID 与临时密码。
    Ready { id: String, password: String },
    /// 等待对端连接。
    Waiting,
    /// 会话已建立。
    Connected { session: String },
    /// 会话已结束。
    Ended { reason: EndReason },
    /// 正在连接对端。
    Connecting,
    /// 媒体流已就绪。
    MediaReady,
    /// 致命错误；进程随后以退出码 1 结束。
    Fatal { code: ErrorCode },
}

/// `Debug` 手写而不是 derive：`Ready` 携带一次性密码，而外壳会在 `RUST_LOG=debug` 下
/// `debug!(?event, ...)` 记录被丢弃的事件（M6 spec §6.2/§11：密码不得进日志）。除密码外的
/// 每个字段都照常渲染，调试信息不因此变少。
impl fmt::Debug for EngineEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready { id, .. } => formatter
                .debug_struct("Ready")
                .field("id", id)
                .field("password", &"<redacted>")
                .finish(),
            Self::Waiting => formatter.write_str("Waiting"),
            Self::Connected { session } => formatter
                .debug_struct("Connected")
                .field("session", session)
                .finish(),
            Self::Ended { reason } => formatter
                .debug_struct("Ended")
                .field("reason", reason)
                .finish(),
            Self::Connecting => formatter.write_str("Connecting"),
            Self::MediaReady => formatter.write_str("MediaReady"),
            Self::Fatal { code } => formatter.debug_struct("Fatal").field("code", code).finish(),
        }
    }
}

impl EngineEvent {
    /// 编码为一条 stdout 行（不含换行）。
    pub fn line(&self) -> String {
        match self {
            Self::Ready { id, password } => format!("evt ready id={id} password={password}"),
            Self::Waiting => "evt waiting".to_owned(),
            Self::Connected { session } => format!("evt connected session={session}"),
            Self::Ended { reason } => format!("evt ended reason={}", reason.text()),
            Self::Connecting => "evt connecting".to_owned(),
            Self::MediaReady => "evt media_ready".to_owned(),
            Self::Fatal { code } => format!("evt fatal code={}", code.text()),
        }
    }

    /// 解析一条 stdout 行；任何畸形输入返回 `None`，绝不 panic。
    pub fn parse(line: &str) -> Option<Self> {
        let mut tokens = line.split(' ');
        if tokens.next()? != "evt" {
            return None;
        }
        let name = tokens.next()?;

        let mut fields: Vec<(&str, &str)> = Vec::new();
        for token in tokens {
            let (key, value) = token.split_once('=')?;
            if key.is_empty() || value.is_empty() || value.contains(' ') {
                return None;
            }
            if fields.iter().any(|(seen, _)| *seen == key) {
                return None;
            }
            fields.push((key, value));
        }

        match name {
            "ready" => {
                let mut id = None;
                let mut password = None;
                for &(key, value) in &fields {
                    match key {
                        "id" => id = Some(value),
                        "password" => password = Some(value),
                        _ => return None,
                    }
                }
                Some(Self::Ready {
                    id: id?.to_owned(),
                    password: password?.to_owned(),
                })
            }
            "waiting" if fields.is_empty() => Some(Self::Waiting),
            "connected" => {
                let session = single_field(&fields, "session")?;
                Some(Self::Connected {
                    session: session.to_owned(),
                })
            }
            "ended" => {
                let reason = EndReason::parse(single_field(&fields, "reason")?)?;
                Some(Self::Ended { reason })
            }
            "connecting" if fields.is_empty() => Some(Self::Connecting),
            "media_ready" if fields.is_empty() => Some(Self::MediaReady),
            "fatal" => {
                let code = ErrorCode::parse(single_field(&fields, "code")?)?;
                Some(Self::Fatal { code })
            }
            _ => None,
        }
    }
}

/// 取恰好一对 `key=value` 且键为 `key` 时的值；字段缺失或出现其他键都返回 `None`。
fn single_field<'a>(fields: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
    match *fields {
        [(seen, value)] if seen == key => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{EndReason, EngineEvent, ErrorCode};

    #[test]
    fn every_variant_round_trips() {
        let events = [
            EngineEvent::Ready {
                id: "482193776".into(),
                password: "73912054".into(),
            },
            EngineEvent::Waiting,
            EngineEvent::Connected {
                session: "17".into(),
            },
            EngineEvent::Ended {
                reason: EndReason::PeerClosed,
            },
            EngineEvent::Connecting,
            EngineEvent::MediaReady,
            EngineEvent::Fatal {
                code: ErrorCode::Auth,
            },
        ];
        for event in events {
            // 先取出唯一的行再断言：`Some(event)` 会移动 `event`，不能在其后再调用 `line()`。
            let line = event.line();
            assert_eq!(EngineEvent::parse(&line), Some(event), "{line}");
        }
    }

    #[test]
    fn malformed_lines_are_rejected() {
        for line in [
            "ready id=1 password=2",             // 没有 evt 前缀
            "evt ready id=482193776",            // 缺 password
            "evt ready id=48 219 password=x",    // 值里有空格
            "evt nope",                          // 未知事件
            "evt fatal code=turbo",              // 未知错误码
            "evt ended reason=turbo",            // 未知结束原因
            "evt ready id=1 password=2 extra=3", // 多余字段
            "evt ready id=1 id=2 password=3",    // 重复字段
        ] {
            assert_eq!(EngineEvent::parse(line), None, "{line}");
        }
    }

    #[test]
    fn debug_never_renders_the_one_time_password() {
        // 外壳在 RUST_LOG=debug 下会 debug!(?event) 记录被丢弃的事件（M6 spec §6.2/§11）：
        // `Ready` 的密码必须被脱敏，其余字段照常可见。
        let event = EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        };
        let rendered = format!("{event:?}");
        assert!(
            !rendered.contains("73912054"),
            "the password leaked into Debug: {rendered}"
        );
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(
            rendered.contains("482193776"),
            "the ID must stay: {rendered}"
        );
    }

    #[test]
    fn debug_keeps_the_non_secret_fields_of_every_variant() {
        let rendered = format!(
            "{:?}|{:?}|{:?}|{:?}",
            EngineEvent::Connected {
                session: "sess-1".into()
            },
            EngineEvent::Ended {
                reason: EndReason::Transport
            },
            EngineEvent::Fatal {
                code: ErrorCode::Auth
            },
            EngineEvent::MediaReady,
        );
        assert!(rendered.contains("sess-1"), "{rendered}");
        assert!(rendered.contains("Transport"), "{rendered}");
        assert!(rendered.contains("Auth"), "{rendered}");
        assert!(rendered.contains("MediaReady"), "{rendered}");
    }

    #[test]
    fn fatal_codes_are_complete() {
        // 每个错误码都必须能编码再解析，防止新增变体时漏掉映射。
        let codes = [
            ErrorCode::Signaling,
            ErrorCode::Auth,
            ErrorCode::Offline,
            ErrorCode::Display,
            ErrorCode::Capture,
            ErrorCode::Encoder,
            ErrorCode::Transport,
            ErrorCode::Config,
            ErrorCode::Internal,
        ];
        for code in codes {
            assert_eq!(
                EngineEvent::parse(&EngineEvent::Fatal { code }.line()),
                Some(EngineEvent::Fatal { code })
            );
        }
    }
}
