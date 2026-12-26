//! 同时发几个请求：每个模型一个闸门，主智能体、子智能体的请求都从这里过。先按 4 个来（模型上的 `maxConcurrency` 能改），被限流就减半、
//! 不够用又没被限流就慢慢加——规则在 friday-core 的 gate，同 Friday。只在请求真正在途时占着：跑工具、等下级、等确认、退避时都不占，
//! 派多少层都不会互相卡死。排队时主智能体最先，其次层数深的。

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use friday_core::gate::{self, Outcome};

use crate::brain::{Context, Event, is_agent_power};
use crate::home::Model;

/// 轮到了、还没被取走的编号
static CALLED: LazyLock<(Mutex<HashSet<u64>>, Condvar)> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);
/// 主智能体的优先级；子智能体用自己的层数
const MAIN: i64 = 1_000;

fn call(admitted: Vec<u64>) {
    if !admitted.is_empty() {
        CALLED.0.lock().unwrap().extend(admitted);
        CALLED.1.notify_all();
    }
}

/// 占着的一个名额；没 leave 就丢掉的（出错了）也会还
pub struct Lane(Option<String>);

impl Lane {
    /// 请求回来了：成没成、是不是被限流。parallel：本地大模型报的同时能算几个（响应头 X-Friday-Parallel）
    pub fn leave(mut self, outcome: Outcome, parallel: Option<i64>) {
        self.give_back(outcome, parallel);
    }

    fn give_back(&mut self, outcome: Outcome, parallel: Option<i64>) {
        let Some(engine) = self.0.take() else { return };
        call(gate::with(&engine, None, |gate| {
            let mut admitted = parallel.map(|n| gate.follow(n, Instant::now()).admitted).unwrap_or_default();
            admitted.extend(gate.release(outcome, Instant::now()).admitted);
            admitted
        }));
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.give_back(Outcome::Failed, None);
    }
}

/// 要发一个请求：有空位马上走，没有就排着（停下了返回 None）。排得久了说一声：子智能体标成等着，主智能体写一行
pub fn enter(model: &Model, context: &Context, cancel: &AtomicBool, on: &mut dyn FnMut(Event)) -> Option<Lane> {
    // 交给 Claude Code 的：一个请求就是一整轮活，中间还会等用户确认。用户自己开的会话不能因为别的会话没做完就排着
    if is_agent_power(model) && context.me.is_none() {
        return Some(Lane(None));
    }
    let engine = model.engine_id();
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let priority = context.me.as_ref().map_or(MAIN, |me| me.depth as i64);
    let queued = gate::with(&engine, model.max_concurrency, |gate| (!gate.try_acquire()).then(|| gate.enqueue(id, priority)));
    let Some(admitted) = queued else { return Some(Lane(Some(engine))) };
    call(admitted);
    let (began, patience) = (Instant::now(), Duration::from_millis(if context.me.is_some() { 300 } else { 2_000 }));
    let mut told = false;
    let mut called = CALLED.0.lock().unwrap();
    let lane = loop {
        if called.remove(&id) {
            break Some(Lane(Some(engine)));
        }
        if cancel.load(Ordering::Relaxed) {
            drop(called);
            // 正好这时轮到了：名额还回去
            let (waiting, admitted) = gate::with(&engine, None, |gate| gate.cancel(id, true));
            call(admitted);
            if !waiting {
                CALLED.0.lock().unwrap().remove(&id);
            }
            break None;
        }
        if !told && began.elapsed() >= patience {
            told = true;
            drop(called);
            match &context.me {
                Some(me) => crate::team::queued(&me.id, true),
                None => {
                    let limit = gate::with(&engine, None, |gate| gate.snapshot().0);
                    on(Event::Notice(format!("{} 同时在回 {limit} 个，排着队", model.model)));
                }
            }
            called = CALLED.0.lock().unwrap();
            continue;
        }
        called = CALLED.1.wait_timeout(called, Duration::from_millis(100)).unwrap().0;
    };
    if let Some(me) = context.me.as_ref().filter(|_| told) {
        crate::team::queued(&me.id, false);
    }
    lane
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::Me;

    /// 只有一个位置：主智能体先走，停下的不占，轮到了却停了的把位置还回去；Claude Code 的主会话不排
    #[test]
    fn main_goes_first_and_the_stopped_give_way() {
        let model = |base: &str| Model {
            base_url: base.into(),
            model: "gate-test".into(),
            max_concurrency: Some(1),
            ..crate::vision::tests::model(true, true)
        };
        let (here, cancel) = (model("http://gate.example/v1"), AtomicBool::new(false));
        let sub = Context {
            me: Some(Me {
                id: String::new(),
                name: String::new(),
                role: String::new(),
                task: String::new(),
                depth: 1,
                tools: None,
                chat: Default::default(),
            }),
            ..Default::default()
        };
        let first = enter(&here, &sub, &cancel, &mut |_| {}).unwrap();
        let order = Mutex::new(Vec::new());
        let (here, sub, order_ref) = (&here, &sub, &order);
        let waiting = |n: usize| {
            while gate::with(&here.engine_id(), None, |gate| gate.snapshot().2) != n {
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let stopped = AtomicBool::new(false);
        let (stopped, waiting) = (&stopped, &waiting);
        std::thread::scope(|scope| {
            scope.spawn(move || assert!(enter(here, sub, stopped, &mut |_| {}).is_none()));
            waiting(1);
            stopped.store(true, Ordering::Relaxed);
            waiting(0);
            for (n, (name, context)) in [("下级", sub.clone()), ("主", Context::default())].into_iter().enumerate() {
                scope.spawn(move || {
                    let lane = enter(here, &context, &AtomicBool::new(false), &mut |_| {}).unwrap();
                    order_ref.lock().unwrap().push(name);
                    lane.leave(Outcome::Failed, None);
                });
                waiting(n + 1);
            }
            // 成功会加名额，两个就一起走了
            first.leave(Outcome::Failed, None);
        });
        assert_eq!(*order.lock().unwrap(), ["主", "下级"]);
        assert_eq!(gate::with(&here.engine_id(), None, |gate| gate.snapshot().1), 0);
        let claude = model("power://claudecode");
        let all: Vec<_> = (0..3).map(|_| enter(&claude, &Context::default(), &cancel, &mut |_| {})).collect();
        assert!(all.iter().all(Option::is_some));
    }
}
