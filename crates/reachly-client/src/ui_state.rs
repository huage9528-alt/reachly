//! 外壳界面的状态机与中文文案（M6 spec §9.5/§9.6）。
//!
//! 这里没有任何 IO、Win32 或线程：外壳把 [`reachly_engine_events::EngineEvent`] 与引擎退出码
//! 喂进来，拿回卡片状态与要执行的 [`Effect`]（起停引擎、复制、隐藏/显示窗口）。纯状态机的好处
//! 是这个仓库里唯一能稳定单测界面行为的层——Win32 外壳（Task 13）只做消息循环与绘制。
//!
//! # 并发规则（§9.6）
//!
//! 同一时刻只允许一个活动会话。原因（spec §9.6 与验收文档）：桌面只有一个光标，被控引擎的
//! 绝对坐标注入会把本地光标抢走；Raw Input 会把 `SendInput` 注入的按键当成自己的输入再转发
//! 出去，等于让远端间接操作第三台机器；两个剪贴板 worker 会互相写，形成回环。
//!
//! 状态机用两条互相印证的约束表达它：
//!
//! - 入站已连接（[`AgentCard::Connected`]）时 [`Action::Connect`] 被拒（[`UiError::AgentBusy`]）；
//! - 入站正在启动/等待/停止时，先停被控引擎（[`Effect::StopAgent`]）并把目标暂存在
//!   [`Model::pending_controller`]，等到 `on_agent_exit` 才发出
//!   [`Effect::SpawnController`]；[`Model::auto_paused`] 记住这次暂停是外壳替用户做的，
//!   出站结束后要还回去，而用户自己点「停止被控」后绝不能擅自重开。
//!
//! # 文案
//!
//! 所有中文文案逐字取自 spec §9.5 的错误表与状态表。`auth` 的文案刻意不承诺错误次数锁定：
//! 代码里没有计数与锁定（见 spec §9.5 的说明），所以界面上也不能这么写。

use reachly_engine_events::{EngineEvent, ErrorCode};

/// 被控引擎异常退出时，卡片内一次性提示（状态行另有「出错了：…」）。
const AGENT_CRASH_NOTICE: &str = "引擎异常退出，请重试";

/// 出站结束、被控引擎按 [`Model::auto_paused`] 自动重开时的提示（spec §9.6：临时密码会变）。
const PASSWORD_UPDATED_NOTICE: &str = "密码已更新";

/// 被控卡片（「这台电脑」）的状态，对应 spec §9.5 的表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCard {
    /// 启动或重试中，还没有密码。
    Starting,
    /// 引擎已就绪，等对方连接；本次引擎生命周期的临时密码在此。
    Waiting { password: String },
    /// 对方正在控制；密码仍然是本次引擎的临时密码。
    Connected { password: String },
    /// 正在停止被控引擎，密码行显示 `—`。
    Stopping,
    /// 用户主动停止过，或引擎正常退出。
    Idle,
    /// 出站会话进行中，被控引擎已停，结束后按 [`Model::auto_paused`] 决定是否重开。
    Paused,
    /// 引擎报错或崩溃；密码作废。
    Failed(ErrorCode),
}

impl AgentCard {
    /// 卡片上可复制的临时密码；没有或为空时返回 `None`（空串不能变成可复制的空内容）。
    fn password(&self) -> Option<&str> {
        match self {
            Self::Waiting { password } | Self::Connected { password } if !password.is_empty() => {
                Some(password)
            }
            _ => None,
        }
    }
}

/// 控端卡片（「连到另一台电脑」）的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControllerCard {
    /// 可以输入，等待用户点「连接」。
    Idle,
    /// 正在连接目标；失败时由 [`ControllerCard::Failed`] 显示错误码对应的文案。
    Connecting { target: String },
    /// 视频已就绪，外壳隐藏，视频窗口在前台。
    Active,
    /// 会话正常结束（连接按钮已可再次使用）。
    Finished,
    /// 连接失败；文案由 [`ErrorCodeMessage::message_zh`] 给出。
    Failed(ErrorCode),
}

/// 状态点的颜色（绘制层映射到 spec §9.2 的 token）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dot {
    /// 中性：启动中、停止中、未开启、已暂停。
    Gray,
    /// 等待连接。
    Accent,
    /// 对方正在控制或出错。
    Danger,
}

/// 外壳需要对引擎/窗口/剪贴板执行的动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// 启动被控引擎。
    SpawnAgent,
    /// 停止被控引擎（外壳会用 `supervisor.stop` 的 `StopOutcome` 折算一个退出码喂回）。
    StopAgent,
    /// 启动控端引擎并随后写 `password <digits>\n` 到 stdin。
    SpawnController { target: String, password: String },
    /// 隐藏外壳（视频窗口接管前台）。
    HideSelf,
    /// 显示外壳。
    ShowSelf,
    /// 把括号里的纯数字放进剪贴板。
    Copy(String),
    /// 卡片内显示 2 秒提示。
    Notice(&'static str),
}

/// 用户在外壳上能触发的动作（按钮/快捷键）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// 点「开启被控」或在失败后点「重试」。
    StartAgent,
    /// 点「停止被控」。
    StopAgent,
    /// 点「连接」；`id`/`password` 是输入框里的原始文本（允许空格、全角数字）。
    Connect { id: String, password: String },
    /// 点设备 ID 旁的「复制」。
    CopyId,
    /// 点临时密码旁的「复制」。
    CopyPassword,
}

/// 界面侧的可预期失败；文案由 [`UiError::message_zh`] 给出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiError {
    /// 设备 ID 不是 9 位数字。
    InvalidDeviceId,
    /// 临时密码不是 8 位数字。
    InvalidPassword,
    /// 对方正在控制这台电脑，此时不能发起出站会话。
    AgentBusy,
}

impl UiError {
    /// 输入框下方错误行的中文文案。
    pub fn message_zh(self) -> &'static str {
        match self {
            Self::InvalidDeviceId => "设备 ID 需要 9 位数字。",
            Self::InvalidPassword => "密码需要 8 位数字。",
            Self::AgentBusy => "对方正在控制这台电脑，结束后才能发起连接",
        }
    }
}

/// 错误码到界面文案的映射（spec §9.5 的错误表）。
///
/// 这里没有写成 `impl ErrorCode`：`ErrorCode` 定义在 `reachly-engine-events`，Rust 不允许在别的
/// crate 里给它加 inherent impl（E0116）。本地 trait 保留了任务书要求的 `code.message_zh()`
/// 调用形状；外壳使用前把本 trait 引入作用域即可。
pub trait ErrorCodeMessage {
    /// 该错误码在界面上显示的一句话：说发生了什么、怎么修。
    fn message_zh(self) -> &'static str;
}

impl ErrorCodeMessage for ErrorCode {
    fn message_zh(self) -> &'static str {
        // 逐字取自 spec §9.5 的错误表。
        match self {
            Self::Auth => "密码不对。请向对方确认本次开启后显示的那 8 位数字。",
            Self::Offline => "对方没在线。确认对方客户端开着、ID 没输错。",
            Self::Signaling => "连不上服务器。检查网络，或在设置里换一个服务器地址。",
            Self::Transport => "连接建立失败（网络限制）。稍后重试。",
            Self::Display => "这台电脑找不到可采集的屏幕。",
            Self::Capture => "屏幕采集失败（可能是显卡驱动或受保护内容）。",
            Self::Encoder => "这台电脑没有可用的硬件编码器。",
            // spec 的表格是「配置有误：<键名>。」，键名由设置对话框另行给出；这里只给通用句。
            Self::Config => "配置有误：请检查设置。",
            Self::Internal => "程序出了点问题，日志在 %LOCALAPPDATA%\\Reachly\\logs。",
        }
    }
}

/// 主界面密码区的（标签，解释）文案：固定密码跨重启不变，临时密码本次有效。
pub fn password_labels(fixed: bool) -> (&'static str, &'static str) {
    if fixed {
        ("固定密码", "固定密码，重启后不变")
    } else {
        ("临时密码", "本次开启有效，停止即失效")
    }
}

/// 界面状态机：外壳的唯一事实来源。
///
/// 字段全部公开是给绘制层读取的；状态变更只能通过本类型的方法（外壳不直接改 `agent` /
/// `controller`，否则密码与 `auto_paused` 会失去一致性）。
#[derive(Debug, Clone)]
pub struct Model {
    /// 本机设备 ID，纯 ASCII 数字（身份文件里的公开 ID，spec §8）。
    pub device_id: String,
    /// 「这台电脑」卡片。
    pub agent: AgentCard,
    /// 「连到另一台电脑」卡片。
    pub controller: ControllerCard,
    /// 出站会话是被外壳「暂停」出来的：结束后必须自动重开被控引擎。
    pub auto_paused: bool,
    /// 等被控引擎退出后才启动的控端目标：`(目标 ID, 密码)`。
    pub pending_controller: Option<(String, String)>,
    /// 当前要在卡片里显示的一次性提示（外壳按时间戳清掉）。
    pub notice: Option<String>,
}

impl Model {
    /// 外壳启动时调用：默认**自动开启被控**，所以从 [`AgentCard::Starting`] 开始
    /// （spec §9.5：重新打开客户端不回到 idle）。
    pub fn new(device_id: String) -> Self {
        Self {
            device_id: sanitize_digits(&device_id),
            agent: AgentCard::Starting,
            controller: ControllerCard::Idle,
            auto_paused: false,
            pending_controller: None,
            notice: None,
        }
    }

    /// 被控引擎的一条事件。返回外壳要执行的副作用。
    pub fn on_agent_event(&mut self, event: EngineEvent) -> Vec<Effect> {
        match event {
            // 引擎的 `ready` 同时带来本次生命周期的临时密码；身份 ID 以 identity 文件为准
            // （spec §8），所以不让事件覆盖 `device_id`。
            EngineEvent::Ready { password, .. } => {
                self.agent = AgentCard::Waiting {
                    password: sanitize_digits(&password),
                };
                Vec::new()
            }
            // `waiting` 总是跟在 `ready` 之后；它没有密码字段，单独的 waiting 无法构成
            // 「等待对方连接」卡片（密码行必须有值），因此保持原状态。
            EngineEvent::Waiting => Vec::new(),
            EngineEvent::Connected { .. } => {
                // 同一引擎生命周期内密码不变：从 Waiting/Connected 继承。
                let password = self.agent.password().unwrap_or_default().to_owned();
                self.agent = AgentCard::Connected { password };
                Vec::new()
            }
            // 一次会话结束，引擎还活着，回到等待（密码仍然有效，spec §9.5）。
            EngineEvent::Ended { .. } => {
                if let AgentCard::Connected { password } = &self.agent {
                    self.agent = AgentCard::Waiting {
                        password: password.clone(),
                    };
                }
                Vec::new()
            }
            EngineEvent::Fatal { code } => {
                self.agent = AgentCard::Failed(code);
                Vec::new()
            }
            // 被控引擎不会发这两个事件（它们属于控端）。
            EngineEvent::Connecting | EngineEvent::MediaReady => Vec::new(),
        }
    }

    /// 被控引擎退出，`code` 是退出码。返回外壳要执行的副作用。
    pub fn on_agent_exit(&mut self, code: i32) -> Vec<Effect> {
        // 这一轮退出是「为了切到控端」而停的：先兑现排队的连接，再谈退出码。
        // 停止可能是强杀（非 0 退出码），但用户点的「连接」不能因此静默消失。
        if let Some((target, password)) = self.pending_controller.take() {
            self.agent = AgentCard::Paused;
            return vec![Effect::SpawnController { target, password }];
        }
        // 引擎先发 `evt fatal`、再以退出码 1 收尾（spec §6.3）：卡片上已经显示的具体错误码
        // 不能被退出码覆盖成泛化的 `Internal`，否则 §9.5 的逐码文案永远看不到（§16 第 9 条）。
        // 退出码 0 出现在 fatal 之后是引擎的异常行为，同样保留已经显示的具体失败。
        if matches!(self.agent, AgentCard::Failed(_)) {
            return Vec::new();
        }
        if code == 0 {
            self.agent = AgentCard::Idle;
            Vec::new()
        } else {
            self.agent = AgentCard::Failed(ErrorCode::Internal);
            self.notice = Some(AGENT_CRASH_NOTICE.to_owned());
            vec![Effect::Notice(AGENT_CRASH_NOTICE)]
        }
    }

    /// 控端引擎的一条事件。
    pub fn on_controller_event(&mut self, event: EngineEvent) -> Vec<Effect> {
        match event {
            // 引擎开始拨号；目标由发起连接时的请求提供，事件本身不带字段。
            EngineEvent::Connecting => {
                let target = match &self.controller {
                    ControllerCard::Connecting { target } => target.clone(),
                    _ => String::new(),
                };
                self.controller = ControllerCard::Connecting { target };
                Vec::new()
            }
            EngineEvent::MediaReady => {
                self.controller = ControllerCard::Active;
                vec![Effect::HideSelf]
            }
            EngineEvent::Fatal { code } => {
                self.controller = ControllerCard::Failed(code);
                Vec::new()
            }
            EngineEvent::Ended { .. } => {
                self.controller = ControllerCard::Finished;
                Vec::new()
            }
            // 控端引擎不会发被控端的事件。
            EngineEvent::Ready { .. } | EngineEvent::Waiting | EngineEvent::Connected { .. } => {
                Vec::new()
            }
        }
    }

    /// 控端引擎退出，`code` 是退出码。返回外壳要执行的副作用（总是先显示自己）。
    pub fn on_controller_exit(&mut self, code: i32) -> Vec<Effect> {
        // 引擎先发 `evt fatal`、再以退出码 1 收尾（spec §6.3）：已经显示的具体错误码（例如
        // `auth`）不能被退出码覆盖成 `internal` 文案。退出码 0 出现在 fatal 之后同样保留
        // 具体失败——「密码不对」比「会话已结束」更接近事实（§16 第 9 条）。
        if !matches!(self.controller, ControllerCard::Failed(_)) {
            self.controller = if code == 0 {
                ControllerCard::Finished
            } else {
                ControllerCard::Failed(ErrorCode::Internal)
            };
        }
        let mut effects = vec![Effect::ShowSelf];
        if self.auto_paused {
            // 暂停是外壳替用户做的：把被控引擎还回去（新引擎 = 新临时密码，spec §9.6 要求
            // 提示「密码已更新」）。
            self.auto_paused = false;
            self.agent = AgentCard::Starting;
            effects.push(Effect::SpawnAgent);
            effects.push(Effect::Notice(PASSWORD_UPDATED_NOTICE));
        } else if matches!(self.agent, AgentCard::Paused) {
            // 直连（出站前是 idle/failed）结束后不能擅自重开：回到「未开启」，
            // 用户自己决定要不要开启被控。
            self.agent = AgentCard::Idle;
        }
        effects
    }

    /// 用户在界面上触发一个动作。`Err` 是可直接显示在控端卡片错误行的文案。
    pub fn request(&mut self, action: Action) -> Result<Vec<Effect>, UiError> {
        match action {
            Action::StartAgent => Ok(self.start_agent()),
            Action::StopAgent => Ok(self.stop_agent()),
            Action::CopyId => Ok(vec![Effect::Copy(sanitize_digits(&self.device_id))]),
            Action::CopyPassword => Ok(self
                .agent
                .password()
                .map(|password| vec![Effect::Copy(password.to_owned())])
                .unwrap_or_default()),
            Action::Connect { id, password } => self.connect(&id, &password),
        }
    }

    /// 「开启被控」/「重试」：只有停下来的状态才能重开，运行中重复点击是 no-op。
    fn start_agent(&mut self) -> Vec<Effect> {
        match self.agent {
            AgentCard::Idle | AgentCard::Failed(_) => {
                self.agent = AgentCard::Starting;
                self.auto_paused = false;
                vec![Effect::SpawnAgent]
            }
            _ => Vec::new(),
        }
    }

    /// 「停止被控」：启动中也可以停（否则启动卡住时用户没有出路）。
    fn stop_agent(&mut self) -> Vec<Effect> {
        match self.agent {
            AgentCard::Starting | AgentCard::Waiting { .. } | AgentCard::Connected { .. } => {
                self.agent = AgentCard::Stopping;
                vec![Effect::StopAgent]
            }
            _ => Vec::new(),
        }
    }

    /// 校验并排队一次出站连接（spec §9.6 的三个并发场景）。
    fn connect(&mut self, raw_id: &str, raw_password: &str) -> Result<Vec<Effect>, UiError> {
        let target = sanitize_digits(raw_id);
        let password = sanitize_digits(raw_password);
        if target.chars().count() != 9 {
            return Err(UiError::InvalidDeviceId);
        }
        if password.chars().count() != 8 {
            return Err(UiError::InvalidPassword);
        }

        match self.agent {
            // 唯一的「活动会话」冲突：对方正在控制这台电脑。
            AgentCard::Connected { .. } => Err(UiError::AgentBusy),
            // 出站会话已经在进行；界面已禁用连接按钮，这里保持静默而不是借用
            // 「对方正在控制」这句不准确的忙碌文案。
            AgentCard::Paused => Ok(Vec::new()),
            // 已经停下来了：直接起控端。
            AgentCard::Idle | AgentCard::Failed(_) => {
                self.auto_paused = false;
                self.agent = AgentCard::Paused;
                self.controller = ControllerCard::Connecting {
                    target: target.clone(),
                };
                Ok(vec![Effect::SpawnController { target, password }])
            }
            // 被控引擎还在（或正在启动）：先停它，退出后再起控端。这次暂停是外壳替用户做的，
            // 出站结束后要还回去。
            AgentCard::Starting | AgentCard::Waiting { .. } => {
                self.auto_paused = true;
                self.queue_controller(target, password)
            }
            // 用户刚点过「停止被控」（或已在停止中）：同样排队等引擎退出，但**保留**
            // `auto_paused` 的原值。手动停止是 false，出站结束后必须停在「未开启」，
            // 不能在这里改写成 true 再擅自把用户刚关掉的被控重开。
            AgentCard::Stopping => self.queue_controller(target, password),
        }
    }

    /// 把一次已校验的出站连接排到被控引擎退出之后；调用方负责 `auto_paused` 的语义。
    fn queue_controller(
        &mut self,
        target: String,
        password: String,
    ) -> Result<Vec<Effect>, UiError> {
        self.agent = AgentCard::Stopping;
        self.pending_controller = Some((target.clone(), password));
        self.controller = ControllerCard::Connecting { target };
        Ok(vec![Effect::StopAgent])
    }

    /// 卡片上要显示的临时密码（按 4 位分组）；没有密码时为 `None`（绘制层显示 `—`）。
    pub fn password_display(&self) -> Option<String> {
        self.agent
            .password()
            .map(|password| group_digits(password, 4))
    }

    /// 设备 ID 的显示形式（9 位按 3 位分组，如 `482 193 776`）。
    pub fn id_display(&self) -> String {
        let digits = sanitize_digits(&self.device_id);
        if digits.chars().count() == 9 {
            group_digits(&digits, 3)
        } else {
            digits
        }
    }

    /// 被控卡片的状态行与状态点颜色（spec §9.5）。
    pub fn status(&self) -> (String, Dot) {
        match &self.agent {
            AgentCard::Starting => ("正在启动…".to_owned(), Dot::Gray),
            AgentCard::Waiting { .. } => ("等待对方连接".to_owned(), Dot::Accent),
            AgentCard::Connected { .. } => ("对方正在控制".to_owned(), Dot::Danger),
            AgentCard::Stopping => ("正在停止…".to_owned(), Dot::Gray),
            AgentCard::Idle => ("未开启".to_owned(), Dot::Gray),
            AgentCard::Paused => ("已暂停：正在控制另一台电脑".to_owned(), Dot::Gray),
            AgentCard::Failed(code) => (format!("出错了：{}", code.message_zh()), Dot::Danger),
        }
    }
}

/// 只保留 ASCII 数字，并把全角数字 `０-９`（U+FF10..U+FF19）折算成 ASCII。
///
/// 输入框允许用户从聊天软件里粘贴带空格/全角的内容；校验与剪贴板都只认纯数字。
pub fn sanitize_digits(raw: &str) -> String {
    raw.chars()
        .filter_map(|character| match character {
            '0'..='9' => Some(character),
            '\u{FF10}'..='\u{FF19}' => char::from_u32(character as u32 - 0xFF10 + u32::from(b'0')),
            _ => None,
        })
        .collect()
}

/// 从左侧起每 `size` 位插一个空格；`size` 只由本模块的常量调用点给出（3/4，非 0）。
fn group_digits(digits: &str, size: usize) -> String {
    let mut grouped = String::with_capacity(digits.len() + digits.len() / size);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && index % size == 0 {
            grouped.push(' ');
        }
        grouped.push(character);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use reachly_engine_events::{EndReason, EngineEvent, ErrorCode};

    use super::{
        Action, AgentCard, ControllerCard, Dot, Effect, ErrorCodeMessage, Model, UiError,
        password_labels, sanitize_digits,
    };

    #[test]
    fn digits_are_sanitized_before_validation() {
        assert_eq!(sanitize_digits("482 193 776"), "482193776");
        assert_eq!(sanitize_digits("４８２１９３７７６"), "482193776");
        assert_eq!(sanitize_digits("abc"), "");
    }

    #[test]
    fn connect_needs_nine_and_eight_digits() {
        let mut model = Model::new("482193776".into());
        assert_eq!(
            model.request(Action::Connect {
                id: "48219377".into(),
                password: "73912054".into()
            }),
            Err(UiError::InvalidDeviceId)
        );
        assert_eq!(
            model.request(Action::Connect {
                id: "482193776".into(),
                password: "7391205".into()
            }),
            Err(UiError::InvalidPassword)
        );
        assert!(
            model
                .request(Action::Connect {
                    id: "482 193 776".into(),
                    password: "7391 2054".into()
                })
                .is_ok()
        );
    }

    #[test]
    fn connecting_while_connected_is_refused_with_a_sentence() {
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        model.on_agent_event(EngineEvent::Connected {
            session: "1".into(),
        });
        let error = model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect_err("busy");
        assert_eq!(error, UiError::AgentBusy);
        assert!(error.message_zh().contains("正在控制"));
    }

    #[test]
    fn a_pending_controller_starts_only_after_the_agent_has_stopped() {
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        let effects = model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("queued");
        assert_eq!(effects, vec![Effect::StopAgent]);
        assert!(model.auto_paused);
        let effects = model.on_agent_exit(0);
        assert_eq!(
            effects,
            vec![Effect::SpawnController {
                target: "111111111".into(),
                password: "22222222".into()
            }]
        );
        assert!(model.pending_controller.is_none());
        assert!(matches!(model.agent, AgentCard::Paused));
    }

    #[test]
    fn copying_sends_plain_digits_and_needs_a_password() {
        let mut model = Model::new("482193776".into());
        assert_eq!(
            model.request(Action::CopyId).expect("copy"),
            vec![Effect::Copy("482193776".into())]
        );
        assert_eq!(model.request(Action::CopyPassword).expect("copy"), vec![]);
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        assert_eq!(
            model.request(Action::CopyPassword).expect("copy"),
            vec![Effect::Copy("73912054".into())]
        );
    }

    #[test]
    fn stopping_returns_to_idle_but_a_crash_reports_failure() {
        let mut model = Model::new("482193776".into());
        model.request(Action::StopAgent).expect("stop");
        assert!(matches!(model.agent, AgentCard::Stopping));
        assert!(model.on_agent_exit(0).is_empty());
        assert!(matches!(model.agent, AgentCard::Idle));
        assert!(model.password_display().is_none());

        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Waiting);
        assert!(matches!(model.on_agent_exit(3)[0], Effect::Notice(_)));
        assert!(matches!(
            model.agent,
            AgentCard::Failed(ErrorCode::Internal)
        ));
    }

    #[test]
    fn outbound_end_restores_the_agent_only_if_it_was_paused() {
        let mut auto = Model::new("482193776".into());
        auto.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        auto.request(Action::Connect {
            id: "111111111".into(),
            password: "22222222".into(),
        })
        .expect("queued");
        auto.on_agent_exit(0);
        auto.on_controller_event(EngineEvent::MediaReady);
        assert!(matches!(auto.controller, ControllerCard::Active));
        let effects = auto.on_controller_exit(0);
        assert!(effects.contains(&Effect::SpawnAgent));
        assert!(matches!(auto.agent, AgentCard::Starting));

        let mut manual = Model::new("482193776".into());
        manual.request(Action::StopAgent).expect("stop");
        manual.on_agent_exit(0);
        manual
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("direct");
        manual.on_controller_exit(0);
        assert!(
            matches!(manual.agent, AgentCard::Idle),
            "a stopped agent must stay stopped"
        );
    }

    #[test]
    fn every_error_code_has_chinese_copy() {
        for code in [
            ErrorCode::Signaling,
            ErrorCode::Auth,
            ErrorCode::Offline,
            ErrorCode::Display,
            ErrorCode::Capture,
            ErrorCode::Encoder,
            ErrorCode::Transport,
            ErrorCode::Config,
            ErrorCode::Internal,
        ] {
            let text = code.message_zh();
            assert!(
                !text.is_empty() && text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "{code:?}"
            );
        }
    }

    #[test]
    fn display_formats_group_digits() {
        let mut model = Model::new("482193776".into());
        assert_eq!(model.id_display(), "482 193 776");
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        assert_eq!(model.password_display().as_deref(), Some("7391 2054"));
    }

    // ---- 以下是任务书之外的补充覆盖：状态可达性、密码保持与文案逐条 ----

    #[test]
    fn status_copy_and_dots_cover_every_agent_state() {
        let mut model = Model::new("482193776".into());
        assert_eq!(model.status(), ("正在启动…".to_owned(), Dot::Gray));

        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        assert_eq!(model.status(), ("等待对方连接".to_owned(), Dot::Accent));

        model.on_agent_event(EngineEvent::Connected {
            session: "1".into(),
        });
        assert_eq!(model.status(), ("对方正在控制".to_owned(), Dot::Danger));

        model.request(Action::StopAgent).expect("stop");
        assert_eq!(model.status(), ("正在停止…".to_owned(), Dot::Gray));

        model.on_agent_exit(0);
        assert_eq!(model.status(), ("未开启".to_owned(), Dot::Gray));

        model.request(Action::StartAgent).expect("start");
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912055".into(),
        });
        model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("queued");
        model.on_agent_exit(0);
        assert_eq!(
            model.status(),
            ("已暂停：正在控制另一台电脑".to_owned(), Dot::Gray)
        );

        // auto_paused 的会话结束后回到 starting，状态行必须跟着变。
        model.on_controller_exit(0);
        assert_eq!(model.status(), ("正在启动…".to_owned(), Dot::Gray));
    }

    #[test]
    fn failure_status_carries_each_code_sentence() {
        for code in [
            ErrorCode::Signaling,
            ErrorCode::Auth,
            ErrorCode::Offline,
            ErrorCode::Display,
            ErrorCode::Capture,
            ErrorCode::Encoder,
            ErrorCode::Transport,
            ErrorCode::Config,
            ErrorCode::Internal,
        ] {
            let mut model = Model::new("482193776".into());
            model.on_agent_event(EngineEvent::Fatal { code });
            assert_eq!(
                model.status(),
                (format!("出错了：{}", code.message_zh()), Dot::Danger),
                "{code:?}"
            );
        }
    }

    #[test]
    fn the_auth_copy_does_not_promise_a_lockout() {
        // M6 spec §9.5：`auth` 的文案刻意不承诺错误次数锁定（代码里没有计数与锁定）。
        assert_eq!(
            ErrorCode::Auth.message_zh(),
            "密码不对。请向对方确认本次开启后显示的那 8 位数字。"
        );
        assert!(!ErrorCode::Auth.message_zh().contains("锁定"));
    }

    #[test]
    fn an_ended_session_returns_to_waiting_with_the_password_kept() {
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        model.on_agent_event(EngineEvent::Connected {
            session: "1".into(),
        });
        assert_eq!(
            model.agent,
            AgentCard::Connected {
                password: "73912054".into()
            },
            "connected keeps the password of the engine that is still alive"
        );
        assert_eq!(
            model.on_agent_event(EngineEvent::Ended {
                reason: EndReason::PeerClosed
            }),
            vec![]
        );
        assert_eq!(
            model.agent,
            AgentCard::Waiting {
                password: "73912054".into()
            }
        );
        assert_eq!(model.password_display().as_deref(), Some("7391 2054"));
    }

    #[test]
    fn a_nonzero_exit_while_stopping_still_fails() {
        let mut model = Model::new("482193776".into());
        model.request(Action::StopAgent).expect("stop");
        let effects = model.on_agent_exit(1);
        assert_eq!(effects.len(), 1);
        assert!(matches!(effects[0], Effect::Notice(_)));
        assert!(matches!(
            model.agent,
            AgentCard::Failed(ErrorCode::Internal)
        ));
        assert!(model.password_display().is_none());
    }

    #[test]
    fn a_queued_controller_starts_even_when_the_agent_exit_code_is_not_zero() {
        // 停止被控可能是强杀（StopOutcome::Killed 折算成非 0 退出码）；用户点的「连接」
        // 不能因为收尸方式而丢掉，否则一次连接请求会静默消失。
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("queued");
        let effects = model.on_agent_exit(-1);
        assert_eq!(
            effects,
            vec![Effect::SpawnController {
                target: "111111111".into(),
                password: "22222222".into()
            }]
        );
        assert!(matches!(model.agent, AgentCard::Paused));
    }

    #[test]
    fn the_queued_controller_gets_sanitized_digits() {
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        model
            .request(Action::Connect {
                id: "１１１１１１１１１".into(),
                password: "２２２２ ２２２２".into(),
            })
            .expect("queued");
        assert_eq!(
            model.pending_controller,
            Some(("111111111".to_owned(), "22222222".to_owned()))
        );
        assert_eq!(
            model.controller,
            ControllerCard::Connecting {
                target: "111111111".into()
            }
        );
        assert!(model.auto_paused);
    }

    #[test]
    fn a_refused_connect_leaves_the_model_untouched() {
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        model.on_agent_event(EngineEvent::Connected {
            session: "1".into(),
        });
        assert_eq!(
            model.request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into()
            }),
            Err(UiError::AgentBusy)
        );
        assert_eq!(
            model.agent,
            AgentCard::Connected {
                password: "73912054".into()
            }
        );
        assert!(!model.auto_paused);
        assert!(model.pending_controller.is_none());
        assert_eq!(model.controller, ControllerCard::Idle);
    }

    #[test]
    fn a_paused_model_ignores_a_second_connect() {
        // 出站会话进行中（paused）时界面已禁用「连接」；状态机对重复请求保持静默，
        // 而不是借用「对方正在控制」这句不准确的忙碌文案。
        let mut model = Model::new("482193776".into());
        model.request(Action::StopAgent).expect("stop");
        model.on_agent_exit(0);
        model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("direct");
        assert!(matches!(model.agent, AgentCard::Paused));
        let effects = model
            .request(Action::Connect {
                id: "333333333".into(),
                password: "44444444".into(),
            })
            .expect("ignored");
        assert!(effects.is_empty());
        assert!(matches!(model.agent, AgentCard::Paused));
        assert!(model.pending_controller.is_none());
    }

    #[test]
    fn start_agent_only_restarts_a_stopped_or_failed_agent() {
        let mut model = Model::new("482193776".into());
        assert_eq!(model.request(Action::StartAgent).expect("noop"), vec![]);
        assert!(matches!(model.agent, AgentCard::Starting));

        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        assert_eq!(model.request(Action::StartAgent).expect("noop"), vec![]);
        assert!(matches!(model.agent, AgentCard::Waiting { .. }));

        model.request(Action::StopAgent).expect("stop");
        model.on_agent_exit(0);
        assert_eq!(
            model.request(Action::StartAgent).expect("start"),
            vec![Effect::SpawnAgent]
        );
        assert!(matches!(model.agent, AgentCard::Starting));

        let mut failed = Model::new("482193776".into());
        failed.on_agent_event(EngineEvent::Fatal {
            code: ErrorCode::Auth,
        });
        assert_eq!(
            failed.request(Action::StartAgent).expect("retry"),
            vec![Effect::SpawnAgent]
        );
        assert!(matches!(failed.agent, AgentCard::Starting));
    }

    #[test]
    fn controller_walks_connecting_active_finished() {
        let mut model = Model::new("482193776".into());
        model.request(Action::StopAgent).expect("stop");
        model.on_agent_exit(0);
        let effects = model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("direct");
        assert_eq!(
            effects,
            vec![Effect::SpawnController {
                target: "111111111".into(),
                password: "22222222".into()
            }]
        );
        assert_eq!(
            model.controller,
            ControllerCard::Connecting {
                target: "111111111".into()
            }
        );
        assert!(!model.auto_paused);

        // 引擎的 connecting 事件不改目标。
        assert_eq!(model.on_controller_event(EngineEvent::Connecting), vec![]);
        assert_eq!(
            model.controller,
            ControllerCard::Connecting {
                target: "111111111".into()
            }
        );

        assert_eq!(
            model.on_controller_event(EngineEvent::MediaReady),
            vec![Effect::HideSelf]
        );
        assert_eq!(model.controller, ControllerCard::Active);

        assert_eq!(
            model.on_controller_event(EngineEvent::Ended {
                reason: EndReason::Transport
            }),
            vec![]
        );
        assert_eq!(model.controller, ControllerCard::Finished);

        assert_eq!(model.on_controller_exit(0), vec![Effect::ShowSelf]);
        assert_eq!(model.controller, ControllerCard::Finished);
        assert!(matches!(model.agent, AgentCard::Idle));
    }

    #[test]
    fn controller_failure_uses_the_error_code_and_exit_status() {
        // 引擎的顺序是 `evt fatal code=…` 然后退出 1（spec §6.3）：卡片必须停在具体错误码上。
        let mut model = Model::new("482193776".into());
        assert_eq!(
            model.on_controller_event(EngineEvent::Fatal {
                code: ErrorCode::Auth
            }),
            vec![]
        );
        assert_eq!(model.controller, ControllerCard::Failed(ErrorCode::Auth));
        assert_eq!(model.on_controller_exit(1), vec![Effect::ShowSelf]);
        assert_eq!(
            model.controller,
            ControllerCard::Failed(ErrorCode::Auth),
            "the exit code must not overwrite the specific failure"
        );

        // 没有先发 fatal 的非 0 退出（真正的崩溃）仍按 internal 处理。
        let mut crashed = Model::new("482193776".into());
        crashed.on_controller_event(EngineEvent::Connecting);
        assert_eq!(crashed.on_controller_exit(1), vec![Effect::ShowSelf]);
        assert_eq!(
            crashed.controller,
            ControllerCard::Failed(ErrorCode::Internal)
        );
    }

    #[test]
    fn a_controller_fatal_survives_a_zero_exit_code() {
        // fatal 之后又报退出码 0 是引擎的异常行为；具体失败比「已结束」更接近事实。
        let mut model = Model::new("482193776".into());
        model.on_controller_event(EngineEvent::Fatal {
            code: ErrorCode::Offline,
        });
        assert_eq!(model.on_controller_exit(0), vec![Effect::ShowSelf]);
        assert_eq!(model.controller, ControllerCard::Failed(ErrorCode::Offline));
    }

    #[test]
    fn an_agent_fatal_survives_the_following_exit() {
        // 被控端同理：fatal → 退出 1（§6.3）不能被覆盖成 internal，也不能再弹泛化的崩溃提示。
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Fatal {
            code: ErrorCode::Signaling,
        });
        assert_eq!(model.on_agent_exit(1), Vec::<Effect>::new());
        assert_eq!(model.agent, AgentCard::Failed(ErrorCode::Signaling));
        assert_eq!(
            model.status().0,
            format!("出错了：{}", ErrorCode::Signaling.message_zh())
        );

        // 退出码 0 出现在 fatal 之后同样保留具体失败。
        let mut zero = Model::new("482193776".into());
        zero.on_agent_event(EngineEvent::Fatal {
            code: ErrorCode::Auth,
        });
        assert_eq!(zero.on_agent_exit(0), Vec::<Effect>::new());
        assert_eq!(zero.agent, AgentCard::Failed(ErrorCode::Auth));
    }

    #[test]
    fn an_auto_paused_agent_is_restarted_even_after_a_failed_controller_exit() {
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("queued");
        model.on_agent_exit(0);
        model.on_controller_event(EngineEvent::Connecting);
        assert_eq!(
            model.on_controller_exit(1),
            vec![
                Effect::ShowSelf,
                Effect::SpawnAgent,
                Effect::Notice("密码已更新")
            ]
        );
        assert!(matches!(model.agent, AgentCard::Starting));
        assert!(!model.auto_paused);
    }

    #[test]
    fn the_auto_paused_restart_announces_the_new_password() {
        // spec §9.6：自动重开被控引擎时临时密码会变，界面提示「密码已更新」。
        // 提示必须与 SpawnAgent 严格同现：没有重开就没有新密码，也就不能提示。
        let mut auto = Model::new("482193776".into());
        auto.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        auto.request(Action::Connect {
            id: "111111111".into(),
            password: "22222222".into(),
        })
        .expect("queued");
        auto.on_agent_exit(0);
        let effects = auto.on_controller_exit(0);
        assert_eq!(
            effects,
            vec![
                Effect::ShowSelf,
                Effect::SpawnAgent,
                Effect::Notice("密码已更新")
            ]
        );

        // 直连（出站前被控是 idle/手动停止）：不发 SpawnAgent，也就没有「密码已更新」。
        let mut direct = Model::new("482193776".into());
        direct.request(Action::StopAgent).expect("stop");
        direct.on_agent_exit(0);
        direct
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("direct");
        let effects = direct.on_controller_exit(0);
        assert!(!effects.contains(&Effect::SpawnAgent), "{effects:?}");
        assert!(
            !effects.contains(&Effect::Notice("密码已更新")),
            "{effects:?}"
        );
    }

    #[test]
    fn a_manual_stop_then_connect_stays_stopped_after_the_outbound_session() {
        // 用户先点「停止被控」，随后点「连接」：排队等引擎退出，但这次暂停不是外壳替用户做的，
        // 出站结束后必须停在「未开启」，不能自动重开。
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Ready {
            id: "482193776".into(),
            password: "73912054".into(),
        });
        model.request(Action::StopAgent).expect("manual stop");
        assert!(matches!(model.agent, AgentCard::Stopping));
        assert!(!model.auto_paused);

        assert_eq!(
            model
                .request(Action::Connect {
                    id: "111111111".into(),
                    password: "22222222".into(),
                })
                .expect("queued"),
            vec![Effect::StopAgent]
        );
        assert!(
            !model.auto_paused,
            "a manual stop must not be rewritten into an automatic pause"
        );
        assert_eq!(
            model.on_agent_exit(0),
            vec![Effect::SpawnController {
                target: "111111111".into(),
                password: "22222222".into()
            }]
        );
        assert!(matches!(model.agent, AgentCard::Paused));

        let effects = model.on_controller_exit(0);
        assert!(
            !effects.contains(&Effect::SpawnAgent),
            "the agent must stay stopped: {effects:?}"
        );
        assert!(matches!(model.agent, AgentCard::Idle));
        assert!(!model.auto_paused);
    }

    #[test]
    fn a_direct_session_after_a_crash_returns_to_idle_and_clears_the_failure() {
        let mut model = Model::new("482193776".into());
        model.on_agent_event(EngineEvent::Fatal {
            code: ErrorCode::Internal,
        });
        model
            .request(Action::Connect {
                id: "111111111".into(),
                password: "22222222".into(),
            })
            .expect("direct");
        assert!(matches!(model.agent, AgentCard::Paused));
        model.on_controller_exit(0);
        assert!(matches!(model.agent, AgentCard::Idle));
    }

    #[test]
    fn ui_errors_all_have_chinese_copy() {
        for error in [
            UiError::InvalidDeviceId,
            UiError::InvalidPassword,
            UiError::AgentBusy,
        ] {
            let text = error.message_zh();
            assert!(
                text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "{error:?}"
            );
        }
        assert_eq!(
            UiError::AgentBusy.message_zh(),
            "对方正在控制这台电脑，结束后才能发起连接"
        );
    }

    #[test]
    fn the_password_labels_follow_the_engine_setting() {
        assert_eq!(password_labels(true), ("固定密码", "固定密码，重启后不变"));
        assert_eq!(
            password_labels(false),
            ("临时密码", "本次开启有效，停止即失效")
        );
    }
}
