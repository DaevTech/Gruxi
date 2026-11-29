use std::sync::{Arc, Mutex, OnceLock};

use arc_swap::ArcSwap;

use crate::config::core::Core;
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::GruxiErrorKind;

pub struct ConfigurationManager {
    core: Arc<ArcSwap<Core>>,
    core_update_lock: Mutex<()>,
}

impl ConfigurationManager {
    pub fn new() -> Self {
        let core = Arc::new(ArcSwap::new(Arc::new(Core::new())));
        Self { core, core_update_lock: Mutex::new(()) }
    }

    pub fn init(&self) -> Result<(), GruxiError> {
        self.load_core()
    }

    fn load_core(&self) -> Result<(), GruxiError> {
        let new_core = Arc::new(Core::load()?);
        self.core.store(new_core);
        Ok(())
    }

    pub fn get_core(&self) -> Arc<ArcSwap<Core>> {
        Arc::clone(&self.core)
    }

    pub fn save_core(&self, core: &Core) -> Result<Arc<Core>, GruxiError> {
        let _guard = self.core_update_lock.lock().map_err(|_| GruxiError::new_with_kind_only(GruxiErrorKind::Internal("Core configuration update lock poisoned")))?;
        core.save()?;
        self.init().map_err(|e| GruxiError::new(e.kind, format!("Core settings saved, but reload failed: {}", e.message)))?;
        Ok(self.core.load_full())
    }
}

static CONFIGURATION_MANAGER_SINGLETON: OnceLock<ConfigurationManager> = OnceLock::new();

pub fn get_configuration_manager() -> &'static ConfigurationManager {
    CONFIGURATION_MANAGER_SINGLETON.get_or_init(|| {
        let manager = ConfigurationManager::new();
        match manager.init() {
            Ok(_) => {},
            Err(e) => panic!("Failed to initialize configuration manager: {:?}", e),
        }
        manager
    })
}
