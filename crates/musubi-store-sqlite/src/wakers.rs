//! Who to tell about jobs that became leasable earlier
//! ([`ControlStore::on_earlier_job`](musubi_model::ControlStore::on_earlier_job)).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use musubi_model::control::{JobWaker, Lane};

/// The wakers of one `control.db`, shared by every handle of this process on
/// it. Another process cannot have one: a node locks its data directory.
#[derive(Default)]
pub(crate) struct Wakers(Mutex<Vec<Weak<JobWaker>>>);

static FILES: LazyLock<Mutex<HashMap<PathBuf, Weak<Wakers>>>> = LazyLock::new(Mutex::default);

impl Wakers {
    /// The wakers of the existing file at `path`.
    pub fn of(path: &Path) -> std::io::Result<Arc<Self>> {
        let path = path.canonicalize()?;
        let mut files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(w) = files.get(&path).and_then(Weak::upgrade) {
            return Ok(w);
        }
        files.retain(|_, w| w.strong_count() > 0);
        let new = Arc::<Self>::default();
        files.insert(path, Arc::downgrade(&new));
        Ok(new)
    }

    pub fn add(&self, wake: Weak<JobWaker>) {
        let mut wakers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        wakers.retain(|w| w.strong_count() > 0);
        wakers.push(wake);
    }

    /// Call after the commit: a woken scheduler reads the store at once.
    pub fn wake(&self, lane: Lane) {
        let wakers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let live: Vec<_> = wakers.iter().filter_map(Weak::upgrade).collect();
        drop(wakers);
        for w in live {
            w(lane);
        }
    }
}
