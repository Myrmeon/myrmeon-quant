//! Completion of one exact execution book frame on one authenticated simulated connection.
use crate::gateway::NotSentReason;
use myrmeon_core::ids::{Digest, InstrumentId};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug)]
struct Publication {
    session: Arc<str>,
    instrument: InstrumentId,
    reference: Digest,
    written: Mutex<Option<bool>>,
    changed: Condvar,
}

#[derive(Clone, Debug)]
pub(crate) struct MarketTicket(Arc<Publication>);

pub(crate) struct MarketWrite(Option<Arc<Publication>>);

impl MarketTicket {
    pub(crate) fn pending(
        session: Arc<str>,
        instrument: InstrumentId,
        reference: Digest,
    ) -> (Self, MarketWrite) {
        let publication = Arc::new(Publication {
            session,
            instrument,
            reference,
            written: Mutex::new(None),
            changed: Condvar::new(),
        });
        (Self(publication.clone()), MarketWrite(Some(publication)))
    }

    pub(crate) fn reference(&self) -> Digest {
        self.0.reference
    }

    pub(crate) fn wait(
        &self,
        session: &str,
        instrument: &InstrumentId,
        mut authorized: impl FnMut() -> Option<NotSentReason>,
    ) -> Result<(), NotSentReason> {
        if self.0.session.as_ref() != session || &self.0.instrument != instrument {
            return Err(NotSentReason::MarketNotWritten);
        }
        loop {
            if let Some(reason) = authorized() {
                return Err(reason);
            }
            let state = self.0.written.lock().unwrap_or_else(|e| e.into_inner());
            match *state {
                Some(true) => return Ok(()),
                Some(false) => return Err(NotSentReason::MarketNotWritten),
                None => {
                    // STOP remains independent. Re-check authority even when the market
                    // publisher has been suspended or is waiting for socket readiness.
                    drop(
                        self.0
                            .changed
                            .wait_timeout(state, Duration::from_millis(10))
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                }
            }
        }
    }
}

impl MarketWrite {
    pub(crate) fn written(mut self) {
        self.complete(true);
    }
    fn complete(&mut self, written: bool) {
        if let Some(receipt) = self.0.take() {
            *receipt.written.lock().unwrap_or_else(|e| e.into_inner()) = Some(written);
            receipt.changed.notify_all();
        }
    }
}

impl Drop for MarketWrite {
    fn drop(&mut self) {
        self.complete(false);
    }
}
