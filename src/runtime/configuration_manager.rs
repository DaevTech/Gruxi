use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;

use crate::config::core::Core;
use crate::error::gruxi_error::GruxiError;

pub struct ConfigurationManager {
    core: Arc<ArcSwap<Core>>,
}

impl ConfigurationManager {
    pub fn new() -> Self {
        let core = Arc::new(ArcSwap::new(Arc::new(Core::new())));
        Self { core }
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
