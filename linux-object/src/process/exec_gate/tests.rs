//! The gate between a remote access and the `execve` that replaces the image
//! it was allowed into.

use super::*;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

fn poll_once<F: Future>(fut: core::pin::Pin<&mut F>) -> Poll<F::Output> {
    let mut cx = Context::from_waker(Waker::noop());
    fut.poll(&mut cx)
}

/// A check made before an `execve` began lets nothing in afterwards; one
/// made against the image that runs now does.
#[test]
fn a_check_made_for_one_image_does_not_open_the_next() {
    let gate = ExecGate::default();
    let checked = gate.seq();
    assert!(gate.enter(checked).is_some());
    assert_eq!(poll_once(pin!(gate.begin_exec())), Poll::Ready(()));
    assert!(gate.enter(checked).is_none());
    assert!(gate.enter(gate.seq()).is_some());
    assert_eq!(gate.inside.load(SeqCst), 0, "a refused entry stays counted");
}

/// An `execve` does not tear the old image down under a page that is being
/// copied: it waits for the copy to leave.
#[test]
fn an_exec_waits_for_the_page_in_flight() {
    let gate = ExecGate::default();
    let page = gate.enter(gate.seq()).unwrap();
    let mut exec = pin!(gate.begin_exec());
    assert_eq!(poll_once(exec.as_mut()), Poll::Pending);
    assert_eq!(poll_once(exec.as_mut()), Poll::Pending);
    drop(page);
    assert_eq!(poll_once(exec.as_mut()), Poll::Ready(()));
}
