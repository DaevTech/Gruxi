use crate::{
    logging::{access_logging::get_access_logging, log_rotation::get_log_rotation},
    runtime::{
        binding_manager::get_binding_manager,
        configuration_manager::get_configuration_manager,
        managed_systems_manager::get_managed_systems_manager,
        site_manager::get_site_manager,
    },
    tls::shared_acme_manager::is_validation_binding,
};
use tokio::sync::OnceCell;

pub struct RuntimeManager;

impl RuntimeManager {
    pub fn new() -> Self {
        Self
    }

    pub async fn init(&mut self) {
        // Init the configuration manager
        let _configuration_manager = get_configuration_manager();

        // Init the static helpers used around the code
        self.init_static_helpers();

        // Start bindings
        self.init_bindings();

        // Start managed external systems
        let _managed_systems_manager = get_managed_systems_manager().await;
    }

    fn init_static_helpers(&self) {
        get_site_manager();
        get_access_logging();
        get_log_rotation();
    }

    fn init_bindings(&mut self) {
        let mut binding_manager = get_binding_manager().lock().expect("binding manager lock poisoned");
        binding_manager.set_global_connection_limit(get_configuration_manager().get_core().load().server_settings.max_connections);
        let bindings = binding_manager.get_configuration_bindings().unwrap_or_default();

        for binding in bindings {
            let is_acme_listener = is_validation_binding(&binding);
            let binding_result = binding_manager.add_binding(binding);
            if let Err(e) = binding_result {
                if is_acme_listener {
                    crate::error!("Failed to start HTTPS binding on port 443. ACME reconciliation will retry: {:?}", e);
                    continue;
                }
                panic!("Failed to add binding: {:?}", e);
            }
        }
    }
}

impl Default for RuntimeManager {
    fn default() -> Self {
        Self::new()
    }
}

static RUNTIME_MANAGER_SINGLETON: OnceCell<RuntimeManager> = OnceCell::const_new();

pub async fn get_runtime_manager() -> &'static RuntimeManager {
    RUNTIME_MANAGER_SINGLETON
        .get_or_init(|| async {
            let mut manager = RuntimeManager::new();
            manager.init().await;
            manager
        })
        .await
}
