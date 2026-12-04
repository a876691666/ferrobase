// id: life-027
// source: pocketbase/pocketbase https://github.com/pocketbase/pocketbase/blob/7f2773ec234b62d0b80ca47c508397cb3d0da3ea/tools/hook/hook_test.go#L24-L46 (MIT, 7f2773ec234b62d0b80ca47c508397cb3d0da3ea)
// go:
//   h.Bind(&Handler[*Event]{
//       Func:     func(e *Event) error { calls += "5"; return e.Next() },
//       Priority: -1,
//   })
//   h.Bind(&Handler[*Event]{
//       Func: func(e *Event) error { calls += "6"; return e.Next() },
//   })
//   h.Bind(&Handler[*Event]{
//       Func: func(e *Event) error { calls += "7"; e.Next(); return errors.New("test") }, // error shouldn't stop the chain
//   })
//   h.Trigger(
//       &Event{},
//       func(e *Event) error { calls += "8"; return e.Next() },
//       func(e *Event) error { calls += "9"; return nil }, // skip next
//       func(e *Event) error { calls += "10"; return e.Next() },
//   )
//   if total := len(h.handlers); total != 7 {
//       t.Fatalf("Expected %d handlers, found %d", 7, total)
//   }
//   expectedCalls := "45123'6789"
//
// Mapping: `h.Bind(&Handler{... Priority})` → `Hook::bind_tagged(tag, priority, ..)`
// (priority ascending, registration order for ties); `h.Trigger(...)`'s
// one-off chained handlers + `e.Next()` → `AsyncHook::trigger_chain` with the
// `ChainEvent::next` cursor, where a handler that returns without calling
// `next()` skips the rest of the chain and the terminal default.
//
// Deviation: in PocketBase a handler may call `e.Next()` and then return an
// error ("error shouldn't stop the chain"), and the remaining handlers still
// run. Ferrobase's `Hook::trigger` stops at the first error and returns it, and
// the async chain propagates the error the same way. The ordering, priority and
// `next()`-skip semantics below are the parity assertions; the
// error-after-next continuation is asserted as Ferrobase's documented contract.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ferrobase_core::{AsyncHook, ChainEvent, Error, Hook, NextFn};

/// Minimal event carrying PocketBase's `e.Next()` cursor contract.
struct ChainProbe {
    calls: Arc<Mutex<String>>,
    next: Option<NextFn<Self>>,
    next_called: bool,
}

impl ChainProbe {
    fn new(calls: Arc<Mutex<String>>) -> Self {
        Self {
            calls,
            next: None,
            next_called: false,
        }
    }

    fn push(&self, call: char) {
        self.calls.lock().expect("chain log").push(call);
    }
}

impl ChainEvent for ChainProbe {
    fn set_next(&mut self, next: Option<NextFn<Self>>) {
        self.next = next;
    }

    fn take_next(&mut self) -> Option<NextFn<Self>> {
        self.next.take()
    }

    fn mark_next_called(&mut self) {
        self.next_called = true;
    }

    fn next_called(&self) -> bool {
        self.next_called
    }
}

#[tokio::test]
async fn life_027() {
    let calls = Arc::new(Mutex::new(String::new()));

    // Sync hook: priority ascending, registration order for equal priorities.
    let mut hook: Hook<u32> = Hook::new();
    let log = Arc::clone(&calls);
    hook.bind_tagged("event", 0, move |_| {
        log.lock().expect("hook log").push('a');
        Ok(())
    });
    let log = Arc::clone(&calls);
    hook.bind_tagged("event", -1, move |_| {
        log.lock().expect("hook log").push('b');
        Ok(())
    });
    let log = Arc::clone(&calls);
    hook.bind(move |_| {
        log.lock().expect("hook log").push('c');
        Ok(())
    });
    assert_eq!(hook.len(), 3, "all three handlers are bound");
    hook.trigger(&mut 0).expect("trigger the sync hook");
    assert_eq!(
        calls.lock().expect("hook log").as_str(),
        "bac",
        "priority -1 runs first, equal priorities keep registration order"
    );

    // Ferrobase contract: the first handler error stops the chain.
    let after_error = Arc::new(AtomicBool::new(false));
    let after_flag = Arc::clone(&after_error);
    let mut hook: Hook<u32> = Hook::new();
    hook.bind(|_| Err(Error::Hook("test".to_owned())));
    hook.bind(move |_| {
        after_flag.store(true, Ordering::SeqCst);
        Ok(())
    });
    let error = hook.trigger(&mut 0).expect_err("the first handler fails");
    assert!(error.to_string().contains("test"));
    assert!(
        !after_error.load(Ordering::SeqCst),
        "Ferrobase stops at the first hook error"
    );

    // Chain: a handler that calls next() continues, one that returns skips the
    // rest and the terminal default (PocketBase's `return nil // skip next`).
    calls.lock().expect("chain log").clear();
    let mut chain: AsyncHook<ChainProbe> = AsyncHook::new();
    chain.bind(|event| {
        Box::pin(async move {
            event.push('1');
            event.next().await
        })
    });
    chain.bind(|event| {
        Box::pin(async move {
            event.push('2');
            Ok(())
        })
    });
    let mut probe = ChainProbe::new(Arc::clone(&calls));
    chain
        .trigger_chain(&mut probe, move |event: &mut ChainProbe| {
            Box::pin(async move {
                event.push('D');
                Ok(())
            })
        })
        .await
        .expect("run the chain");
    assert_eq!(
        calls.lock().expect("chain log").as_str(),
        "12",
        "returning without next() skips the later handler and the default"
    );

    // A handler that calls next() reaches the terminal default.
    calls.lock().expect("chain log").clear();
    let mut chain: AsyncHook<ChainProbe> = AsyncHook::new();
    chain.bind(|event| {
        Box::pin(async move {
            event.push('1');
            event.next().await
        })
    });
    let mut probe = ChainProbe::new(Arc::clone(&calls));
    chain
        .trigger_chain(&mut probe, move |event: &mut ChainProbe| {
            Box::pin(async move {
                event.push('D');
                Ok(())
            })
        })
        .await
        .expect("run the chain");
    assert_eq!(
        calls.lock().expect("chain log").as_str(),
        "1D",
        "next() runs the terminal default exactly once"
    );
}
