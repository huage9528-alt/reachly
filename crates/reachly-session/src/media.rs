//! 会话层与具体 WebRTC 实现之间的接缝。
//!
//! 门面只依赖 [`MediaBackend`]：生产实现 [`WebrtcMedia`] 用
//! [`reachly_transport::WebrtcTransport`] 建连并交出视频句柄；测试注入 fake 后端，
//! 因此门面的 loopback 测试不需要真实 PeerConnection。

use std::sync::{Arc, Mutex, MutexGuard};

use reachly_transport::{PeerConfig, Transport, VideoReceiver, VideoSender, WebrtcTransport};

use crate::SessionError;

/// 建传输并交出媒体句柄的工厂。
///
/// 之所以是工厂而不是直接传 `Arc<dyn Transport>`：受控端要为**每一台**接进来的控端
/// 新建一条发送端连接；控端则要在建连后、远端轨到达时再取视频接收句柄。
#[async_trait::async_trait]
pub trait MediaBackend: Send + Sync {
    /// 受控端：建一条发送端连接，并交出视频发送句柄。
    ///
    /// fake 后端没有真实的 webrtc 媒体句柄，返回 `None`；生产实现返回 `Some`。
    async fn create_offerer(
        &self,
    ) -> Result<(Arc<dyn Transport>, Option<VideoSender>), SessionError>;

    /// 控端：建一条接收端连接（`Recvonly` transceiver）。
    async fn create_answerer(&self) -> Result<Arc<dyn Transport>, SessionError>;

    /// 控端：远端轨到达后取出视频接收句柄。
    ///
    /// 第一个 RTP 包到达前返回 `None`（`on_track` 尚未触发）；调用方应先等
    /// `transport().events()` 里的 [`reachly_transport::TransportEvent::RemoteTrackOpened`]。
    fn take_video_receiver(&self) -> Option<VideoReceiver> {
        None
    }
}

/// 生产实现：基于 [`WebrtcTransport`] 的 [`MediaBackend`]。
#[derive(Default)]
pub struct WebrtcMedia {
    config: PeerConfig,
    /// 控端的接收端连接：`take_video_receiver` 需要从同一条连接上取远端轨。
    answerer: Mutex<Option<Arc<WebrtcTransport>>>,
}

impl WebrtcMedia {
    /// 用给定的建连参数构造。
    pub fn new(config: PeerConfig) -> Self {
        Self {
            config,
            answerer: Mutex::new(None),
        }
    }

    fn lock_answerer(&self) -> MutexGuard<'_, Option<Arc<WebrtcTransport>>> {
        // 这里没有会 panic 的临界区，锁中毒也不该丢掉已建好的连接。
        self.answerer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait::async_trait]
impl MediaBackend for WebrtcMedia {
    async fn create_offerer(
        &self,
    ) -> Result<(Arc<dyn Transport>, Option<VideoSender>), SessionError> {
        let (transport, video_sender) = WebrtcTransport::offerer(self.config.clone()).await?;
        let transport: Arc<dyn Transport> = transport;
        Ok((transport, Some(video_sender)))
    }

    async fn create_answerer(&self) -> Result<Arc<dyn Transport>, SessionError> {
        let transport = WebrtcTransport::answerer(self.config.clone()).await?;
        {
            let mut slot = self.lock_answerer();
            *slot = Some(Arc::clone(&transport));
        }
        let transport: Arc<dyn Transport> = transport;
        Ok(transport)
    }

    fn take_video_receiver(&self) -> Option<VideoReceiver> {
        let transport = Arc::clone(self.lock_answerer().as_ref()?);
        transport.start_video_receiver()
    }
}
