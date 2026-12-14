//! Arrival order of tool calls. rmcp handles every request in a task of its
//! own and those tasks may start in any order, so calls a client sends
//! without waiting for the answers could reach Blender swapped. Each call is
//! stamped when it is read, waits until every earlier call has been sent to
//! Blender (or has finished without sending anything), and lets the next one
//! go as soon as it holds the connection's writer. Only the sending is
//! ordered: replies, image encoding and everything after still overlap.

use rmcp::RoleServer;
use rmcp::model::{ClientRequest, GetExtensions, JsonRpcMessage};
use rmcp::service::{RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{IntoTransport, Transport};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

#[derive(Default)]
struct Line {
    /// Stamps handed out so far.
    issued: u64,
    /// The oldest call not yet let through: every earlier one was.
    front: u64,
    /// Calls let through ahead of the front.
    ahead: BTreeSet<u64>,
}

/// The place of one call in the line. Dropping it lets the next call go.
pub struct Turn {
    seq: u64,
    line: Arc<watch::Sender<Line>>,
    released: AtomicBool,
}

impl Turn {
    /// Waits until every earlier call has been sent or has finished.
    pub async fn wait(&self) {
        let mut rx = self.line.subscribe();
        // The sender lives in self, so the channel cannot close.
        let _ = rx.wait_for(|line| line.front >= self.seq).await;
    }

    /// Lets the next call go. Only the first call counts.
    pub fn release(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        self.line.send_modify(|line| {
            if self.seq != line.front {
                line.ahead.insert(self.seq);
                return;
            }
            line.front += 1;
            while line.ahead.remove(&line.front) {
                line.front += 1;
            }
        });
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.release();
    }
}

/// Hands out turns in the order calls arrive.
#[derive(Clone, Default)]
pub struct Order {
    line: Arc<watch::Sender<Line>>,
}

impl Order {
    pub fn stamp(&self) -> Arc<Turn> {
        let mut seq = 0;
        self.line.send_modify(|line| {
            seq = line.issued;
            line.issued += 1;
        });
        Arc::new(Turn {
            seq,
            line: self.line.clone(),
            released: AtomicBool::new(false),
        })
    }
}

tokio::task_local! {
    static CURRENT: Arc<Turn>;
}

/// Runs a call once its turn has come; without a turn, right away.
pub async fn in_turn<F: Future>(turn: Option<Arc<Turn>>, call: F) -> F::Output {
    match turn {
        Some(turn) => {
            turn.wait().await;
            CURRENT.scope(turn, call).await
        }
        None => call.await,
    }
}

tokio::task_local! {
    static KEPT: ();
}

/// Runs a send that must not let the next call go: the same tool call sends
/// again, and no other call may come between the two.
pub async fn keeping_turn<F: Future>(send: F) -> F::Output {
    KEPT.scope((), send).await
}

/// Lets the call after the running one go: it holds the writer to Blender, or
/// has nothing to send. Does nothing outside a stamped call.
pub fn let_next_go() {
    if KEPT.try_with(|_| ()).is_err() {
        let _ = CURRENT.try_with(|turn| turn.release());
    }
}

/// A transport that stamps each tool call with its turn as it is read.
pub struct Stamped<T> {
    inner: T,
    order: Order,
}

/// Wraps a transport so that its tool calls are stamped as they are read.
pub fn stamped<A, E>(
    io: impl IntoTransport<RoleServer, E, A>,
) -> Stamped<impl Transport<RoleServer, Error = E>>
where
    E: std::error::Error + Send + Sync + 'static,
{
    Stamped {
        inner: io.into_transport(),
        order: Order::default(),
    }
}

impl<T: Transport<RoleServer>> Transport<RoleServer> for Stamped<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        let mut message = self.inner.receive().await;
        if let Some(JsonRpcMessage::Request(request)) = &mut message
            && let ClientRequest::CallToolRequest(_) = request.request
        {
            let turn = self.order.stamp();
            request.request.extensions_mut().insert(turn);
        }
        message
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn calls_go_in_stamp_order_whatever_order_they_start_in() {
        let order = Order::default();
        let turns: Vec<_> = (0..32).map(|_| order.stamp()).collect();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        // Start them last first.
        for turn in turns.into_iter().rev() {
            let sent = sent.clone();
            tasks.push(tokio::spawn(in_turn(Some(turn), async move {
                tokio::task::yield_now().await;
                sent.lock().unwrap().push(CURRENT.with(|t| t.seq));
                let_next_go();
            })));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(*sent.lock().unwrap(), (0..32).collect::<Vec<u64>>());
    }

    #[tokio::test]
    async fn a_call_waits_until_every_earlier_one_has_gone() {
        let order = Order::default();
        let (first, second, third) = (order.stamp(), order.stamp(), order.stamp());
        let waiting = tokio::spawn(async move { third.wait().await });
        // The second one going early does not let the third pass the first.
        second.release();
        settle().await;
        assert!(!waiting.is_finished());
        // A call that ends without sending anything lets the line move on.
        drop(first);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the third call goes")
            .unwrap();
    }

    #[tokio::test]
    async fn a_kept_turn_is_let_go_by_the_send_after_it() {
        let order = Order::default();
        let (first, second) = (order.stamp(), order.stamp());
        let waiting = tokio::spawn(async move { second.wait().await });
        in_turn(Some(first), async {
            keeping_turn(async { let_next_go() }).await;
            settle().await;
            assert!(!waiting.is_finished(), "nothing may come between");
            let_next_go();
            waiting.await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_cancelled_call_does_not_block_the_line() {
        let order = Order::default();
        let (first, second, third) = (order.stamp(), order.stamp(), order.stamp());
        let cancelled = tokio::spawn(in_turn(Some(second), std::future::pending::<()>()));
        let waiting = tokio::spawn(async move { third.wait().await });
        settle().await;
        cancelled.abort();
        first.release();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the third call goes")
            .unwrap();
    }

    #[tokio::test]
    async fn releasing_twice_or_outside_a_call_changes_nothing() {
        let_next_go();
        let order = Order::default();
        let (first, second, third) = (order.stamp(), order.stamp(), order.stamp());
        first.release();
        first.release();
        second.wait().await;
        let waiting = tokio::spawn(async move { third.wait().await });
        settle().await;
        assert!(
            !waiting.is_finished(),
            "the third call must wait for the second"
        );
        drop(second);
        waiting.await.unwrap();
    }

    #[tokio::test]
    async fn only_tool_calls_are_stamped_and_in_arrival_order() {
        let (client, server) = tokio::io::duplex(4096);
        let mut transport = stamped(tokio::io::split(server));
        let (_, mut write) = tokio::io::split(client);
        let lines = [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scene","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"scene","arguments":{}}}"#,
        ];
        for line in lines {
            tokio::io::AsyncWriteExt::write_all(&mut write, format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut stamps = Vec::new();
        for _ in lines {
            let Some(JsonRpcMessage::Request(request)) = transport.receive().await else {
                panic!("a request");
            };
            stamps.push(
                request
                    .request
                    .extensions()
                    .get::<Arc<Turn>>()
                    .map(|t| t.seq),
            );
        }
        assert_eq!(stamps, [Some(0), None, Some(1)]);
    }
}
