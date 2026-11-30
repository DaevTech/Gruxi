use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use arc_swap::ArcSwap;

use crate::config::{binding::Binding, core::Core};
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::GruxiErrorKind;
use crate::file::file_reader_cache::reload_file_reader_cache;
use crate::runtime::binding_manager::{BindingManager, get_binding_manager};
use crate::runtime::site_manager::{SiteManager, get_site_manager};
use crate::telemetry::init::get_telemetry_binding;
use crate::tls::http_tls::validate_admin_certificate;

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
        let _guard = self.lock_core_updates()?;
        // Get the current core before saving the new one
        let old_core = self.get_core().load_full();
        if !core.admin_portal.tls_automatic_enabled {
            validate_admin_certificate(&core.admin_portal).map_err(|error| GruxiError::new(GruxiErrorKind::AdminApi(crate::error::gruxi_error_enums::AdminApiError::InvalidRequest), error))?;
        }
        // Save the new core configuration to disk
        core.save()?;
        // Reload the core configuration to ensure the in-memory state is consistent with the saved state
        self.init().map_err(|e| GruxiError::new(e.kind, format!("Core settings saved, but reload failed: {}", e.message)))?;
        // After being saved, we check the diff, to check if we should reload some stuff
        let new_core = self.core.load_full();
        self.check_core_diff(&old_core, &new_core)?;

        Ok(new_core)
    }

    pub(crate) fn lock_core_updates(&self) -> Result<MutexGuard<'_, ()>, GruxiError> {
        self.core_update_lock
            .lock()
            .map_err(|_| GruxiError::new_with_kind_only(GruxiErrorKind::Internal("Core configuration update lock poisoned")))
    }

    pub(crate) fn set_generated_admin_tls_paths(&self, _guard: &MutexGuard<'_, ()>, cert_path: &str, key_path: &str) -> Arc<Core> {
        let mut core = self.core.load_full().as_ref().clone();
        core.admin_portal.tls_certificate_path = Some(cert_path.to_string());
        core.admin_portal.tls_key_path = Some(key_path.to_string());
        let core = Arc::new(core);
        self.core.store(Arc::clone(&core));
        core
    }

    fn check_core_diff(&self, old_core: &Core, new_core: &Core) -> Result<(), GruxiError> {
        self.apply_core_diff(old_core, new_core, get_site_manager(), get_binding_manager(), get_telemetry_binding())
    }

    pub(crate) fn apply_core_diff(&self, old_core: &Core, new_core: &Core, sites: &SiteManager, bindings: &Mutex<BindingManager>, telemetry_binding: Binding) -> Result<(), GruxiError> {
        if old_core.tls_settings != new_core.tls_settings {
            sites.notify_bindings_changed();
        }
        // Check for file cache changes
        if old_core.file_cache != new_core.file_cache || old_core.caching != new_core.caching || old_core.gzip != new_core.gzip || old_core.http_caching != new_core.http_caching {
            reload_file_reader_cache();
        }

        // Check for binding config changes
        if old_core.server_settings.max_connection_duration_seconds != new_core.server_settings.max_connection_duration_seconds {
            let binding_manager = bindings.lock().map_err(|_| {
                GruxiError::new(
                    GruxiErrorKind::Internal("Binding manager lock poisoned"),
                    "Core settings saved and reloaded, but binding configuration could not be updated".to_string(),
                )
            })?;
            binding_manager.update_config_on_bindings();
        }
        let old_admin = &old_core.admin_portal;
        let new_admin = &new_core.admin_portal;
        let admin_result = if old_admin.domain_name != new_admin.domain_name
            || old_admin.tls_automatic_enabled != new_admin.tls_automatic_enabled
            || old_admin.tls_certificate_path != new_admin.tls_certificate_path
            || old_admin.tls_key_path != new_admin.tls_key_path
        {
            sites
                .refresh_admin_tls(new_admin)
                .map_err(|error| GruxiError::new(error.kind, format!("Core settings saved and reloaded, but admin TLS refresh failed: {}", error.message)))
        } else {
            Ok(())
        };
        let telemetry_result = bindings.lock()
            .map_err(|_| GruxiError::new(GruxiErrorKind::Internal("Binding manager lock poisoned"), "Core settings saved and reloaded, but telemetry could not be updated".to_string()))
            .and_then(|mut bindings| sites.update_telemetry(&mut bindings, telemetry_binding, new_core))
            .map_err(|error| GruxiError::new(error.kind, format!("Core settings saved and reloaded, but telemetry update failed: {}", error.message)));
        match (admin_result, telemetry_result) {
            (Err(admin), Err(telemetry)) => Err(GruxiError::new(admin.kind, format!("{}; {}", admin.message, telemetry.message))),
            (Err(error), _) | (_, Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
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
