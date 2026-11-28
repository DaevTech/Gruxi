use crate::config::binding::save_default_bindings;
use crate::config::configuration::CURRENT_CONFIGURATION_VERSION;
use crate::config::site::save_default_site;
use crate::database::database_migration::migrate_database;
use crate::database::database_schema::{get_schema_version, set_schema_version};
use crate::external_connections::managed_system::php_cgi;
use crate::info;
use sqlite::Connection;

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

fn load_php_cgi_handlers(connection: &Connection) -> Result<Vec<php_cgi::PhpCgi>, String> {
    let mut statement = connection
        .prepare("SELECT id, name, request_timeout, concurrent_threads, executable FROM php_cgi_handlers")
        .map_err(|e| format!("Failed to prepare PHP-CGI handlers query: {}", e))?;

    let mut handlers = Vec::new();
    while let sqlite::State::Row = statement.next().map_err(|e| format!("Failed to execute PHP-CGI handlers query: {}", e))? {
        let handler_id: String = statement.read(0).map_err(|e| format!("Failed to read handler id: {}", e))?;
        let name: String = statement.read(1).map_err(|e| format!("Failed to read name: {}", e))?;
        let request_timeout: i64 = statement.read(2).map_err(|e| format!("Failed to read request_timeout: {}", e))?;
        let concurrent_threads: i64 = statement.read(3).map_err(|e| format!("Failed to read concurrent_threads: {}", e))?;
        let executable: String = statement.read(4).map_err(|e| format!("Failed to read executable: {}", e))?;

        handlers.push(php_cgi::PhpCgi::new(handler_id, name, request_timeout as u32, concurrent_threads as u32, executable));
    }

    Ok(handlers)
}
