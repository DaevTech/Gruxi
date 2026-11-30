use std::sync::{Arc, Mutex, OnceLock};

use arc_swap::ArcSwap;

use crate::config::core::Core;
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::GruxiErrorKind;
use crate::file::file_reader_cache::reload_file_reader_cache;
use crate::runtime::binding_manager::get_binding_manager;

pub struct ConfigurationManager {
    core: Arc<ArcSwap<Core>>,
    core_update_lock: Mutex<()>,
}

impl ConfigurationManager {
    pub fn new() -> Self {
        let core = Arc::new(ArcSwap::new(Arc::new(Core::new())));
        Self {
            core,
            core_update_lock: Mutex::new(()),
        }
    }

    pub fn init(&self) -> Result<(), GruxiError> {
        let new_core = Arc::new(Core::load()?);
        self.core.store(new_core);
        Ok(())
    }

    pub fn get_core(&self) -> Arc<ArcSwap<Core>> {
        Arc::clone(&self.core)
    }

    pub fn save_core(&self, core: &Core) -> Result<Arc<Core>, GruxiError> {
        let _guard = self
            .core_update_lock
            .lock()
            .map_err(|_| GruxiError::new_with_kind_only(GruxiErrorKind::Internal("Core configuration update lock poisoned")))?;
        // Get the current core before saving the new one
        let old_core = self.get_core().load_full();
        // Save the new core configuration to disk
        core.save()?;
        // Reload the core configuration to ensure the in-memory state is consistent with the saved state
        self.init().map_err(|e| GruxiError::new(e.kind, format!("Core settings saved, but reload failed: {}", e.message)))?;
        // After being saved, we check the diff, to check if we should reload some stuff
        let new_core = self.core.load_full();
        self.check_core_diff(&old_core, &new_core)?;

        Ok(new_core)
    }

    fn check_core_diff(&self, old_core: &Core, new_core: &Core) -> Result<(), GruxiError> {
        // Check for file cache changes
        if old_core.file_cache != new_core.file_cache || old_core.caching != new_core.caching || old_core.gzip != new_core.gzip || old_core.http_caching != new_core.http_caching {
            reload_file_reader_cache();
        }

        // Check for binding config changes
        if old_core.server_settings.max_connection_duration_seconds != new_core.server_settings.max_connection_duration_seconds {
            let binding_manager = get_binding_manager().lock().map_err(|_| {
                GruxiError::new(
                    GruxiErrorKind::Internal("Binding manager lock poisoned"),
                    "Core settings saved and reloaded, but binding configuration could not be updated".to_string(),
                )
            })?;
            binding_manager.update_config_on_bindings();
        }
        Ok(())
    }
}

static CONFIGURATION_MANAGER_SINGLETON: OnceLock<ConfigurationManager> = OnceLock::new();

pub fn get_configuration_manager() -> &'static ConfigurationManager {
    CONFIGURATION_MANAGER_SINGLETON.get_or_init(|| {
        let manager = ConfigurationManager::new();
        match manager.init() {
            Ok(_) => {}
            Err(e) => panic!("Failed to initialize configuration manager: {:?}", e),
        }
        manager
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::binding::Binding;
    use crate::runtime::binding_manager::BindingRuntimeConfiguration;
    use std::time::Duration;

    #[tokio::test]
    async fn binding_config_core_timeout_change_updates_live_bindings() {
        let manager = get_configuration_manager();
        let binding = Binding {
            ip: "127.0.0.1".to_string(),
            port: 0,
            ..Binding::new()
        };
        let new_core = manager.get_core().load_full();
        let mut old_core = new_core.as_ref().clone();
        old_core.server_settings.max_connection_duration_seconds ^= 1;
        let runtime = {
            let mut bindings = get_binding_manager().lock().unwrap();
            bindings.add_binding(binding.clone(), BindingRuntimeConfiguration::from(&old_core)).unwrap();
            Arc::clone(bindings.get_binding_runtimes().iter().find(|runtime| runtime.binding.id == binding.id).unwrap())
        };

        manager.check_core_diff(&new_core, &new_core).unwrap();
        assert_eq!(
            runtime.config.load().hard_connection_timeout,
            Duration::from_secs(old_core.server_settings.max_connection_duration_seconds)
        );
        manager.check_core_diff(&old_core, &new_core).unwrap();
        assert_eq!(
            runtime.config.load().hard_connection_timeout,
            Duration::from_secs(new_core.server_settings.max_connection_duration_seconds)
        );
        assert!(!runtime.stop_binding_token.is_cancelled());
        get_binding_manager().lock().unwrap().remove_binding(&binding.id);
    }
}
