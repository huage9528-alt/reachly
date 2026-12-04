//! 「最新值覆盖」单槽通道。
//!
//! 采集路径的语义是「最新帧生效」：旧帧在新帧到达后没有任何保留价值，排队只会增加端到端延迟，
//! 而且会让采集线程在消费者变慢时被反压。因此这里不是队列，而是一个容量为 1 的槽位：
//! `send` 覆盖旧值且**永不阻塞**，`try_recv` 取走当前值，重复取返回 `None`。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

struct Slot<T> {
    value: Mutex<Option<T>>,
    closed: AtomicBool,
}

/// 单槽通道的生产端；`send` 覆盖旧值，不排队、不阻塞。
///
/// 可克隆：采集层在重建时需要把同一个槽位的发送端交给新一代会话，消费者始终只持有一个接收端。
pub struct LatestSender<T>(Arc<Slot<T>>);

impl<T> Clone for LatestSender<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// 单槽通道的消费端；`try_recv` 取走最新值。
pub struct LatestReceiver<T>(Arc<Slot<T>>);

/// 消费端已经关闭（被丢弃），生产端不应再发送。
#[derive(Debug, PartialEq, Eq)]
pub struct Closed;

/// 创建一个容量为 1 的「最新值覆盖」通道。
pub fn latest<T>() -> (LatestSender<T>, LatestReceiver<T>) {
    let slot = Arc::new(Slot {
        value: Mutex::new(None),
        closed: AtomicBool::new(false),
    });
    (LatestSender(Arc::clone(&slot)), LatestReceiver(slot))
}

impl<T> LatestSender<T> {
    /// 覆盖旧值。不阻塞、不排队——这正是采集路径要的语义。
    pub fn send(&self, value: T) -> Result<(), Closed> {
        if self.0.closed.load(Ordering::Acquire) {
            return Err(Closed);
        }
        // 槽位里的值总是一个完整对象，锁被 poison 只说明持锁线程 panic 过，
        // 数据本身仍然有效；采集路径不能因为一次 panic 就永久停摆。
        let mut guard = self.0.value.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(value);
        Ok(())
    }
}

impl<T> LatestReceiver<T> {
    /// 取走当前值；没有新值返回 `None`。不等待、不自旋。
    pub fn try_recv(&self) -> Option<T> {
        let mut guard = self.0.value.lock().unwrap_or_else(PoisonError::into_inner);
        guard.take()
    }

    /// 关闭通道：之后所有 `send` 返回 [`Closed`]。`Drop` 时自动关闭。
    pub fn close(&self) {
        self.0.closed.store(true, Ordering::Release);
    }
}

impl<T> Drop for LatestReceiver<T> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::latest;

    #[test]
    fn receiver_sees_only_latest_value() {
        let (tx, rx) = latest::<u32>();
        tx.send(1).expect("send 1");
        tx.send(2).expect("send 2");
        tx.send(3).expect("send 3");
        assert_eq!(rx.try_recv(), Some(3));
        assert_eq!(rx.try_recv(), None, "value must be consumed once");
    }

    #[test]
    fn send_fails_after_receiver_dropped() {
        let (tx, rx) = latest::<u32>();
        drop(rx);
        assert!(tx.send(1).is_err());
    }

    #[test]
    fn send_never_blocks_when_receiver_is_slow() {
        let (tx, rx) = latest::<u32>();
        for i in 0..10_000 {
            tx.send(i).expect("send must not block");
        }
        assert_eq!(rx.try_recv(), Some(9_999));
    }

    #[test]
    fn overwriting_a_value_drops_the_replaced_one_immediately() {
        // 采集层依赖这一点：被新帧覆盖的旧 `CapturedFrame` 必须马上 drop，从而关闭 WGC 帧、
        // 把帧池缓冲还回去；否则帧池（只有 2 个缓冲）会饿死。
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DropCounter(Arc<AtomicUsize>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = latest::<DropCounter>();
        tx.send(DropCounter(Arc::clone(&dropped))).expect("send 1");
        tx.send(DropCounter(Arc::clone(&dropped))).expect("send 2");
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            1,
            "the value replaced by send must be dropped on the sender side"
        );
        assert!(rx.try_recv().is_some());
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            2,
            "dropping the value received from try_recv must release it too"
        );
    }
}
