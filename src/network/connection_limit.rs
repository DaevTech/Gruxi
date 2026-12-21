use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub struct ConnectionLimit {
    usage: Mutex<ConnectionUsage>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionUsage {
    pub limit: u32,
    pub active: u32,
}

impl ConnectionLimit {
    pub fn new(limit: u32) -> Self {
        Self {
            usage: Mutex::new(ConnectionUsage { limit, active: 0 }),
        }
    }

    pub fn set_limit(&self, limit: u32) {
        self.usage.lock().unwrap().limit = limit;
    }

    pub(crate) fn usage(&self) -> ConnectionUsage {
        *self.usage.lock().unwrap()
    }

    pub fn try_acquire(self: &Arc<Self>) -> Option<ConnectionPermit> {
        let mut usage = self.usage.lock().unwrap();
        if usage.active >= usage.limit {
            return None;
        }
        usage.active += 1;
        Some(ConnectionPermit(self.clone()))
    }
}

pub struct ConnectionPermit(Arc<ConnectionLimit>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.usage.lock().unwrap().active -= 1;
    }
}
