use crate::{
    logging::{access_logging::get_access_logging, log_rotation::get_log_rotation},
    runtime::{
        binding_manager::{BindingRuntimeConfiguration, get_binding_manager},
        configuration_manager::get_configuration_manager,
        managed_systems_manager::get_managed_systems_manager,
        site_manager::get_site_manager,
    },
};
use std::time::Duration;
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
        let core_config = get_configuration_manager().get_core().load();
        let runtime_binding_configuration = BindingRuntimeConfiguration {
            hard_connection_timeout: Duration::from_secs(core_config.server_settings.max_connection_duration_seconds),
        };

        let mut binding_manager = get_binding_manager().lock().expect("binding manager lock poisoned");

        let bindings = match binding_manager.get_configuration_bindings() {
            Ok(bindings) => bindings,
            Err(_) => Vec::new(),
        };

        for binding in bindings {
            let binding_result = binding_manager.add_binding(binding.clone(), runtime_binding_configuration.clone());
            // We panic on binding problems during initialization
            if let Err(e) = binding_result {
                panic!("Failed to add binding: {:?}", e);
            }
        }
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
