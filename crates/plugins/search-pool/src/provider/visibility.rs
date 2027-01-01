//! Only the per-view listing is speculative. A shared preset refresh
//! (possibly requested in another window) must be allowed to finish.
use super::CancelToken;

#[derive(Default)]
pub(super) struct Relisting {
    hidden: bool,
    running: bool,
    dirty: bool,
    active: Option<CancelToken>,
}

impl Relisting {
    pub(super) fn request(&mut self) -> bool {
        self.dirty = true;
        self.schedule()
    }

    pub(super) fn show(&mut self, visible: bool) -> bool {
        self.hidden = !visible;
        if self.hidden
            && let Some(pass) = self.active.take()
        {
            pass.cancel();
            self.dirty = true;
        }
        self.schedule()
    }

    fn schedule(&mut self) -> bool {
        if self.hidden || self.running || !self.dirty {
            return false;
        }
        self.running = true;
        true
    }

    // Under the same lock as request: an update arriving as the worker
    // leaves either gets the current worker or starts exactly one new one.
    pub(super) fn next(&mut self, lifetime: &CancelToken) -> Option<CancelToken> {
        self.active = None;
        if self.hidden || !self.dirty || lifetime.is_cancelled() {
            self.running = false;
            return None;
        }
        self.dirty = false;
        let pass = lifetime.child();
        self.active = Some(pass.clone());
        Some(pass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_pool_coalesces_changes_and_never_loses_a_resume() {
        let mut listing = Relisting::default();
        let lifetime = CancelToken::new();
        assert!(listing.request());
        let old = listing.next(&lifetime).unwrap();
        assert!(!listing.show(false));
        assert!(old.is_cancelled());
        assert!(!listing.request());
        assert!(!listing.show(true)); // old worker still alive
        assert!(!listing.next(&lifetime).unwrap().is_cancelled());
        assert!(listing.next(&lifetime).is_none());
        assert!(!listing.show(false));
        assert!(!listing.show(true)); // nothing changed
        assert!(!listing.show(false));
        for _ in 0..100 {
            assert!(!listing.request());
        }
        assert!(listing.show(true));
        assert!(!listing.show(true));
        assert!(listing.next(&lifetime).is_some());
        assert!(listing.next(&lifetime).is_none());
    }
}
