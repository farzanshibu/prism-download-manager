//! The chosen networks (see [`crate::networks`]) and running downloads.

use anyhow::Result;
use prism_engine::NetworkView;

use super::Core;
use super::jobs::Job;
use crate::networks::{NetworkInfo, Networks, describe};

impl Core {
    /// The networks this computer is connected to.
    pub async fn networks(&self) -> Result<Vec<NetworkInfo>> {
        let engine = self.0.engine.clone();
        let list = tokio::task::spawn_blocking(move || engine.networks()).await??;
        Ok(describe(&list))
    }

    /// Moves running downloads after the settings changed. `before`: the ids until then.
    pub(super) fn apply_networks(&self, before: &[String]) {
        let ids = self.settings().connection.networks.ids();
        if ids == before {
            return;
        }
        let running: Vec<_> = {
            let st = self.0.state.lock();
            st.jobs.values().filter_map(Job::network_handle).collect()
        };
        for handle in running {
            handle.set_networks(&ids);
        }
    }
}

/// What each chosen network does for a running download (empty: the system's route).
pub(super) fn of_job(job: Option<&Job>, settings: &Networks) -> Vec<NetworkView> {
    let mut networks = job
        .and_then(Job::network_handle)
        .map(|h| h.snapshot().networks)
        .unwrap_or_default();
    for n in &mut networks {
        // Not connected since the start: the engine knows only its id.
        if n.name == n.id
            && let Some(c) = settings.chosen.iter().find(|c| c.id == n.id)
        {
            n.name = c.name.clone();
            n.kind = c.kind;
        }
    }
    networks
}
