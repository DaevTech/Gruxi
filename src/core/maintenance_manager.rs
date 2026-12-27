use std::sync::OnceLock;

use crate::{runtime::site_manager::get_site_manager, trace};

pub struct MaintenanceManager {}

impl MaintenanceManager {
    pub fn new() -> Self {
        MaintenanceManager {}
    }

    pub async fn initiate_maintenance(&self) {
        tokio::spawn(Self::perform_maintenance());
    }

    async fn perform_maintenance() {
        // We wait for 10 seconds before starting anything
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;

        let manager = get_maintenance_manager();

        loop {
            // Start timer
            let start_time = std::time::Instant::now();

            trace!("Starting maintenance tasks");

            // Rate limiter maintenance
            manager.do_rate_limiter_maintenance();

            trace!("Finished maintenance tasks in {:?}", start_time.elapsed());

            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    }

    fn do_rate_limiter_maintenance(&self) {
        trace!("Performing rate limiter maintenance");
        let start_time = std::time::Instant::now();

        // Get the site manager, to get each site's rate limiter and perform maintenance
        let site_runtimes = get_site_manager().get_sites();
        for site_runtime in site_runtimes {
            let site = &site_runtime.site;
            if let Some(rate_limiter) = &site.rate_limiter {
                rate_limiter.perform_maintenance();
            }
        }

        trace!("Finished rate limiter maintenance in {:?}", start_time.elapsed());
    }
}

static MAINTENANCE_MANAGER_SINGLETON: OnceLock<MaintenanceManager> = OnceLock::new();

pub fn get_maintenance_manager() -> &'static MaintenanceManager {
    MAINTENANCE_MANAGER_SINGLETON.get_or_init(MaintenanceManager::new)
}
