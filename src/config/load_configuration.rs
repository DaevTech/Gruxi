use crate::config::binding::save_default_bindings;
use crate::config::configuration::CURRENT_CONFIGURATION_VERSION;
use crate::config::site::save_default_site;
use crate::database::database_migration::migrate_database;
use crate::database::database_schema::{get_schema_version, set_schema_version};
use crate::info;

// Load the configuration from the database or create a default one if it doesn't exist
pub fn init() {
    // Get our current schema version from db
    let schema_version = get_schema_version();

    // Determine if we need to migrate
    if schema_version > 0 && schema_version < CURRENT_CONFIGURATION_VERSION {
        info!(
            "Database schema version {} is older than current version {}, migrating...",
            schema_version, CURRENT_CONFIGURATION_VERSION
        );
        migrate_database();
    }

    // Load configuration
    if schema_version == 0 {
        // No configuration exist, so we create a default configuration here
        save_default_bindings();
        save_default_site();

        info!("No configuration - Default binding and sites on port 80 and 443 created");

        // Update schema version to value of constant CURRENT_CONFIGURATION_VERSION
        let set_schema_version_result = set_schema_version(CURRENT_CONFIGURATION_VERSION).map_err(|e| vec![format!("Failed to set schema version: {}", e)]);
        if let Err(e) = set_schema_version_result {
            panic!("Failed to set schema version: {:?}", e);
        }
    }
}
