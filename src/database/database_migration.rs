use sqlite::Connection;

use crate::{core::database_connection::get_database_connection, database::database_schema::get_schema_version};

type Migration = (i32, i32, fn(&Connection) -> Result<(), sqlite::Error>);

const MIGRATIONS: &[Migration] = &[
    (2, 3, migrate_db_2_to_3),
    (3, 4, migrate_db_3_to_4),
    (4, 5, migrate_db_4_to_5),
    (5, 6, migrate_db_5_to_6),
    (6, 7, migrate_db_6_to_7),
    (7, 8, migrate_db_7_to_8),
    (8, 9, migrate_db_8_to_9),
    (9, 10, migrate_db_9_to_10),
    (10, 11, migrate_db_10_to_11),
    (11, 12, migrate_db_11_to_12),
    (12, 13, migrate_db_12_to_13),
    (13, 14, migrate_db_13_to_14),
    (14, 15, migrate_db_14_to_15),
    (15, 16, migrate_db_15_to_16),
    (16, 17, migrate_db_16_to_17),
    (17, 18, migrate_db_17_to_18),
    (18, 19, migrate_db_18_to_19),
    (19, 20, migrate_db_19_to_20),
];

pub fn migrate_database() -> i32 {
    // Get our current schema version from db
    let schema_version = get_schema_version();
    if schema_version < 1 {
        return 0;
    }

    let connection_result = get_database_connection();
    let connection = match connection_result {
        Ok(conn) => conn,
        Err(e) => {
            panic!("Failed to get database connection for migration: {}", e);
        }
    };

    apply_migrations(&connection, schema_version)
}

fn apply_migrations(connection: &Connection, mut schema_version: i32) -> i32 {
    for &(from, to, migrate) in MIGRATIONS {
        if schema_version == from {
            if let Err(e) = migrate_db_helper(connection, from, to, migrate) {
                panic!("Database migration from version {} to {} failed: {}", from, to, e);
            }
            schema_version = to;
        }
    }

    schema_version
}

fn migrate_db_helper(connection: &Connection, from_version: i32, to_version: i32, migration_fn: fn(&Connection) -> Result<(), sqlite::Error>) -> Result<(), String> {
    if let Err(e) = connection.execute("BEGIN IMMEDIATE TRANSACTION;") {
        return Err(format!("Failed to begin transaction for database migration from version {} to {}: {}", from_version, to_version, e));
    }

    let migration_result: Result<(), sqlite::Error> = (|| {
        migration_fn(connection)?;

        // Update schema version
        connection.execute(format!("UPDATE gruxi SET gruxi_value = '{}' WHERE gruxi_key = 'schema_version';", to_version))?;

        Ok(())
    })();

    match migration_result {
        Ok(()) => {
            if let Err(e) = connection.execute("COMMIT;") {
                let _ = connection.execute("ROLLBACK;");
                return Err(format!("Failed to commit transaction for database migration from version {} to {}: {}", from_version, to_version, e));
            }
        }
        Err(e) => {
            let _ = connection.execute("ROLLBACK;");
            return Err(format!("Failed to migrate database from version {} to {}: {}", from_version, to_version, e));
        }
    };

    Ok(())
}

fn migrate_db_2_to_3(connection: &Connection) -> Result<(), sqlite::Error> {
    // Add "server_software_spoof" to "php_processors" table
    connection.execute("ALTER TABLE php_processors ADD COLUMN server_software_spoof TEXT NOT NULL DEFAULT '';")?;
    Ok(())
}

fn migrate_db_3_to_4(connection: &Connection) -> Result<(), sqlite::Error> {
    // Add "tls_automatic_enabled" to "sites" table
    connection.execute("ALTER TABLE sites ADD COLUMN tls_automatic_enabled BOOLEAN NOT NULL DEFAULT 0;")?;
    Ok(())
}

fn migrate_db_4_to_5(connection: &Connection) -> Result<(), sqlite::Error> {
    // Remove "tls_certificate_cache_path" from "server_settings" table
    connection.execute("DELETE from server_settings WHERE setting_key = 'tls_certificate_cache_path';")?;
    // Remove "file_cache_cache_item_time_between_checks" from "server_settings" table
    connection.execute("DELETE from server_settings WHERE setting_key = 'file_cache_cache_item_time_between_checks';")?;
    // Update "file_cache_cleanup_thread_interval" to be "file_cache_update_thread_interval" in "server_settings" table
    connection.execute("UPDATE server_settings SET setting_key = 'file_cache_update_thread_interval' WHERE setting_key = 'file_cache_cleanup_thread_interval';")?;

    Ok(())
}

fn migrate_db_5_to_6(connection: &Connection) -> Result<(), sqlite::Error> {
    // On sites, for the fields "tls_cert_path" and "tls_key_path", remove any "./certs" part or "certs/" part from the beginning of the path, since we now consider these paths to be relative to the certificates directory if they are not absolute paths. This is to simplify the paths and avoid confusion.
    connection.execute("UPDATE sites SET tls_cert_path = TRIM(REPLACE(tls_cert_path, './certs', ''), '/') WHERE tls_cert_path LIKE './certs/%';")?;
    connection.execute("UPDATE sites SET tls_cert_path = TRIM(REPLACE(tls_cert_path, 'certs', ''), '/') WHERE tls_cert_path LIKE 'certs/%';")?;
    connection.execute("UPDATE sites SET tls_key_path = TRIM(REPLACE(tls_key_path, './certs', ''), '/') WHERE tls_key_path LIKE './certs/%';")?;
    connection.execute("UPDATE sites SET tls_key_path = TRIM(REPLACE(tls_key_path, 'certs', ''), '/') WHERE tls_key_path LIKE 'certs/%';")?;
    // Do the same for the "admin_portal_tls_certificate_path" and "admin_portal_tls_key_path" settings in the "server_settings" table
    connection.execute("UPDATE server_settings SET setting_value = TRIM(REPLACE(setting_value, './certs', ''), '/') WHERE setting_key IN ('admin_portal_tls_certificate_path', 'admin_portal_tls_key_path') AND setting_value LIKE './certs/%';")?;
    connection.execute("UPDATE server_settings SET setting_value = TRIM(REPLACE(setting_value, 'certs', ''), '/') WHERE setting_key IN ('admin_portal_tls_certificate_path', 'admin_portal_tls_key_path') AND setting_value LIKE 'certs/%';")?;

    Ok(())
}

fn migrate_db_6_to_7(connection: &Connection) -> Result<(), sqlite::Error> {
    // Add "force_tls", "force_tls_port", and "canonical_host" to "sites" table
    connection.execute("ALTER TABLE sites ADD COLUMN force_tls BOOLEAN NOT NULL DEFAULT 0;")?;
    connection.execute("ALTER TABLE sites ADD COLUMN force_tls_port INTEGER NOT NULL DEFAULT 443;")?;
    connection.execute("ALTER TABLE sites ADD COLUMN canonical_host TEXT NOT NULL DEFAULT '';")?;
    Ok(())
}

fn migrate_db_7_to_8(connection: &Connection) -> Result<(), sqlite::Error> {
    // Add "is_telemetry" to "bindings" table
    connection.execute("ALTER TABLE bindings ADD COLUMN is_telemetry BOOLEAN NOT NULL DEFAULT 0;")?;
    Ok(())
}

fn migrate_db_8_to_9(connection: &Connection) -> Result<(), sqlite::Error> {
    // Remove two fields used in file cache config that are no longer used.
    connection.execute("DELETE from server_settings WHERE setting_key = 'file_cache_forced_eviction_threshold';")?;
    connection.execute("DELETE from server_settings WHERE setting_key = 'file_cache_update_thread_interval';")?;

    Ok(())
}

fn migrate_db_9_to_10(connection: &Connection) -> Result<(), sqlite::Error> {
    // Remote the is_telemtetry and is_admin fields from the bindings table, as we never set it from configuration
    connection.execute("ALTER TABLE bindings DROP COLUMN is_telemetry;")?;
    connection.execute("ALTER TABLE bindings DROP COLUMN is_admin;")?;

    Ok(())
}

fn migrate_db_10_to_11(connection: &Connection) -> Result<(), sqlite::Error> {
    // Add "protocol" to "bindings" table
    connection.execute("ALTER TABLE bindings ADD COLUMN protocol TEXT NOT NULL DEFAULT 'tcp';")?;
    Ok(())
}

fn migrate_db_11_to_12(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("ALTER TABLE php_cgi_handlers DROP COLUMN request_timeout;")?;
    Ok(())
}

fn migrate_db_12_to_13(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("DELETE FROM server_settings WHERE setting_key = 'max_connection_duration_seconds';")
}

fn migrate_db_13_to_14(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("ALTER TABLE sites ADD COLUMN is_short_lived_caches_allowed INTEGER NOT NULL DEFAULT 0 CHECK(is_short_lived_caches_allowed IN (0, 1));")?;
    connection.execute("ALTER TABLE sites ADD COLUMN file_cache_is_enabled INTEGER NOT NULL DEFAULT 0 CHECK(file_cache_is_enabled IN (0, 1));")?;
    connection.execute("ALTER TABLE sites ADD COLUMN file_cache_cache_item_size INTEGER NOT NULL DEFAULT 1000 CHECK(typeof(file_cache_cache_item_size) = 'integer' AND file_cache_cache_item_size > 0);")?;
    connection.execute("ALTER TABLE sites ADD COLUMN file_cache_max_size_per_file INTEGER NOT NULL DEFAULT 1048576 CHECK(typeof(file_cache_max_size_per_file) = 'integer' AND file_cache_max_size_per_file > 0);")?;
    connection.execute("ALTER TABLE sites ADD COLUMN file_cache_max_item_lifetime INTEGER NOT NULL DEFAULT 60 CHECK(typeof(file_cache_max_item_lifetime) = 'integer' AND file_cache_max_item_lifetime > 0);")?;
    connection.execute("ALTER TABLE sites ADD COLUMN http_caching_is_enabled INTEGER NOT NULL DEFAULT 0 CHECK(http_caching_is_enabled IN (0, 1));")?;
    connection.execute(
        "UPDATE sites SET
           is_short_lived_caches_allowed = COALESCE((SELECT CASE setting_value WHEN 'true' THEN 1 WHEN 'false' THEN 0 ELSE -1 END FROM server_settings WHERE setting_key = 'caching_is_short_lived_caches_allowed' LIMIT 1), 1),
           http_caching_is_enabled = COALESCE((SELECT CASE setting_value WHEN 'true' THEN 1 WHEN 'false' THEN 0 ELSE -1 END FROM server_settings WHERE setting_key = 'http_caching_enabled_caching' LIMIT 1), 1),
           file_cache_is_enabled = COALESCE((SELECT CASE setting_value WHEN 'true' THEN 1 WHEN 'false' THEN 0 ELSE -1 END FROM server_settings WHERE setting_key = 'file_cache_is_enabled' LIMIT 1), 1),
           file_cache_cache_item_size = COALESCE((SELECT setting_value FROM server_settings WHERE setting_key = 'file_cache_cache_item_size' LIMIT 1), 1000),
           file_cache_max_size_per_file = COALESCE((SELECT setting_value FROM server_settings WHERE setting_key = 'file_cache_max_size_per_file' LIMIT 1), 1048576),
           file_cache_max_item_lifetime = COALESCE((SELECT setting_value FROM server_settings WHERE setting_key = 'file_cache_max_item_lifetime' LIMIT 1), 60);"
    )?;
    connection.execute(
        "DELETE FROM server_settings WHERE setting_key IN (
          'caching_is_short_lived_caches_allowed', 'http_caching_enabled_caching',
          'file_cache_is_enabled', 'file_cache_cache_item_size',
          'file_cache_max_size_per_file', 'file_cache_max_item_lifetime'
        );"
    )
}

fn migrate_db_14_to_15(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("ALTER TABLE sites ADD COLUMN access_log_path TEXT;")?;
    connection.execute("UPDATE sites SET access_log_path = CASE WHEN access_log_enabled != 0 THEN access_log_file ELSE NULL END;")?;
    connection.execute("ALTER TABLE sites DROP COLUMN access_log_enabled;")?;
    connection.execute("ALTER TABLE sites DROP COLUMN access_log_file;")?;
    connection.execute("ALTER TABLE sites RENAME COLUMN access_log_path TO access_log_file;")
}

fn migrate_db_15_to_16(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("ALTER TABLE sites ADD COLUMN rewrite_is_enabled INTEGER NOT NULL DEFAULT 0 CHECK(rewrite_is_enabled IN (0, 1));")?;
    connection.execute("ALTER TABLE sites ADD COLUMN header_is_enabled INTEGER NOT NULL DEFAULT 0 CHECK(header_is_enabled IN (0, 1));")?;
    connection.execute("UPDATE sites SET rewrite_is_enabled = (rewrite_functions != ''), header_is_enabled = (extra_headers != '');")
}

fn migrate_db_16_to_17(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("CREATE TABLE IF NOT EXISTS generated_tls_certificates (owner TEXT PRIMARY KEY, cert_path TEXT NOT NULL, key_path TEXT NOT NULL, hostnames TEXT NOT NULL);")
}

fn migrate_db_17_to_18(connection: &Connection) -> Result<(), sqlite::Error> {
    let mut statement = connection.prepare("SELECT setting_value FROM server_settings WHERE setting_key = 'tls_account_email'")?;
    if statement.next()? == sqlite::State::Row {
        let email = statement.read::<String, _>(0)?;
        if !email.trim().is_empty() {
            let cache_dir = crate::file::app_paths::get_app_paths().certificates_dir.join("cache");
            crate::tls::shared_acme_manager::migrate_account_keys(&cache_dir, email.trim())
                .map_err(|error| sqlite::Error { code: None, message: Some(format!("Failed to migrate ACME account keys: {error}")) })?;
        }
    }
    drop(statement);
    connection.execute("DELETE FROM server_settings WHERE setting_key = 'tls_account_email'")
}

fn migrate_db_18_to_19(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("ALTER TABLE bindings ADD COLUMN max_connections INTEGER NOT NULL DEFAULT 4096 CHECK(max_connections BETWEEN 1 AND 4294967295);")
}

fn migrate_db_19_to_20(connection: &Connection) -> Result<(), sqlite::Error> {
    connection.execute("ALTER TABLE sites ADD COLUMN rate_limit_is_enabled INTEGER NOT NULL DEFAULT 0 CHECK(rate_limit_is_enabled IN (0, 1));")?;
    connection.execute("ALTER TABLE sites ADD COLUMN site_rate_limit INTEGER NOT NULL DEFAULT 0 CHECK(typeof(site_rate_limit) = 'integer' AND site_rate_limit BETWEEN 0 AND 4294967295);")?;
    connection.execute("ALTER TABLE sites ADD COLUMN ip_rate_limit INTEGER NOT NULL DEFAULT 0 CHECK(typeof(ip_rate_limit) = 'integer' AND ip_rate_limit BETWEEN 0 AND 4294967295);")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::database_schema::DatabaseSchema;

    #[test]
    fn generated_tls_migration_preserves_existing_certificate_paths() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute("CREATE TABLE sites (id TEXT, tls_cert_path TEXT, tls_key_path TEXT);
            INSERT INTO sites VALUES ('site-1', 'legacy-cert.pem', 'legacy-key.pem');").unwrap();
        migrate_db_16_to_17(&connection).unwrap();
        let mut site = connection.prepare("SELECT tls_cert_path, tls_key_path FROM sites WHERE id = 'site-1'").unwrap();
        assert_eq!(site.next().unwrap(), sqlite::State::Row);
        assert_eq!(site.read::<String, _>(0).unwrap(), "legacy-cert.pem");
        assert_eq!(site.read::<String, _>(1).unwrap(), "legacy-key.pem");
        let mut generated = connection.prepare("SELECT COUNT(*) FROM generated_tls_certificates").unwrap();
        assert_eq!(generated.next().unwrap(), sqlite::State::Row);
        assert_eq!(generated.read::<i64, _>(0).unwrap(), 0);
    }

    #[test]
    fn migrations_run_in_sequence_from_version_2() {
        let connection = sqlite::open(":memory:").unwrap();
        connection
            .execute("CREATE TABLE gruxi (gruxi_key TEXT, gruxi_value TEXT); INSERT INTO gruxi VALUES ('schema_version', '2');")
            .unwrap();
        connection
            .execute("CREATE TABLE php_processors (id TEXT); CREATE TABLE php_cgi_handlers (id TEXT, request_timeout INTEGER);")
            .unwrap();
        connection
            .execute("CREATE TABLE sites (id TEXT PRIMARY KEY, tls_cert_path TEXT, tls_key_path TEXT, rewrite_functions TEXT NOT NULL DEFAULT '', extra_headers TEXT NOT NULL DEFAULT '', access_log_enabled BOOLEAN NOT NULL DEFAULT 0, access_log_file TEXT NOT NULL DEFAULT ''); CREATE TABLE bindings (id TEXT, is_admin BOOLEAN);")
            .unwrap();
        connection
            .execute(
                "CREATE TABLE server_settings (setting_key TEXT, setting_value TEXT);
                INSERT INTO server_settings VALUES ('max_connection_duration_seconds', '120'), ('max_body_size', '1024'), ('tls_account_email', '');",
            )
            .unwrap();
        connection.execute("INSERT INTO sites (id, tls_cert_path, tls_key_path) VALUES ('site-1', './certs/site.pem', 'certs/key.pem');").unwrap();

        connection.execute("INSERT INTO bindings (id) VALUES ('binding-1');").unwrap();

        assert_eq!(apply_migrations(&connection, 2), 20);

        let mut version = connection.prepare("SELECT gruxi_value FROM gruxi WHERE gruxi_key = 'schema_version'").unwrap();
        assert_eq!(version.next().unwrap(), sqlite::State::Row);
        assert_eq!(version.read::<String, _>(0).unwrap(), "20");
        let mut settings = connection.prepare("SELECT setting_key, setting_value FROM server_settings").unwrap();
        assert_eq!(settings.next().unwrap(), sqlite::State::Row);
        assert_eq!(settings.read::<String, _>(0).unwrap(), "max_body_size");
        assert_eq!(settings.read::<String, _>(1).unwrap(), "1024");
        assert_eq!(settings.next().unwrap(), sqlite::State::Done);
        let mut site = connection.prepare("SELECT tls_cert_path, tls_key_path, force_tls_port, is_short_lived_caches_allowed, file_cache_is_enabled, http_caching_is_enabled FROM sites").unwrap();
        assert_eq!(site.next().unwrap(), sqlite::State::Row);
        assert_eq!(site.read::<String, _>(0).unwrap(), "site.pem");
        assert_eq!(site.read::<String, _>(1).unwrap(), "key.pem");
        assert_eq!(site.read::<i64, _>(2).unwrap(), 443);
        for index in 3..=5 { assert_eq!(site.read::<i64, _>(index).unwrap(), 1); }
        let mut rate_limit = connection.prepare("SELECT rate_limit_is_enabled, site_rate_limit, ip_rate_limit FROM sites").unwrap();
        assert_eq!(rate_limit.next().unwrap(), sqlite::State::Row);
        assert_eq!(rate_limit.read::<i64, _>(0).unwrap(), 0);
        assert_eq!(rate_limit.read::<i64, _>(1).unwrap(), 0);
        assert_eq!(rate_limit.read::<i64, _>(2).unwrap(), 0);
        assert!(connection.prepare("SELECT server_software_spoof FROM php_processors").is_ok());
        let mut binding = connection.prepare("SELECT protocol, max_connections FROM bindings WHERE id = 'binding-1'").unwrap();
        assert_eq!(binding.next().unwrap(), sqlite::State::Row);
        assert_eq!(binding.read::<String, _>(0).unwrap(), "tcp");
        assert_eq!(binding.read::<i64, _>(1).unwrap(), 4096);
        assert!(connection.prepare("SELECT is_admin FROM bindings").is_err());
        assert!(connection.prepare("SELECT is_telemetry FROM bindings").is_err());
        assert!(connection.prepare("SELECT request_timeout FROM php_cgi_handlers").is_err());
    }

    #[test]
    fn migrations_leave_unmatched_versions_unchanged() {
        let connection = sqlite::open(":memory:").unwrap();
        assert_eq!(apply_migrations(&connection, 1), 1);
        assert_eq!(apply_migrations(&connection, 20), 20);
    }

    #[test]
    fn migration_enables_features_with_existing_data() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute(
            "CREATE TABLE gruxi (gruxi_key TEXT, gruxi_value TEXT);
             INSERT INTO gruxi VALUES ('schema_version', '15');
             CREATE TABLE sites (id TEXT PRIMARY KEY, rewrite_functions TEXT NOT NULL, extra_headers TEXT NOT NULL);
             INSERT INTO sites VALUES ('both', 'OnlyWebRootIndexForSubdirs', 'X-Test=value'), ('empty', '', ''), ('header', '', 'X-Test=value');"
        ).unwrap();
        migrate_db_helper(&connection, 15, 16, migrate_db_15_to_16).unwrap();
        let mut rows = connection.prepare("SELECT id, rewrite_functions, extra_headers, rewrite_is_enabled, header_is_enabled FROM sites ORDER BY id").unwrap();
        for (id, rewrite, header, rewrite_enabled, header_enabled) in [
            ("both", "OnlyWebRootIndexForSubdirs", "X-Test=value", 1, 1),
            ("empty", "", "", 0, 0),
            ("header", "", "X-Test=value", 0, 1),
        ] {
            assert_eq!(rows.next().unwrap(), sqlite::State::Row);
            assert_eq!(rows.read::<String, _>(0).unwrap(), id);
            assert_eq!(rows.read::<String, _>(1).unwrap(), rewrite);
            assert_eq!(rows.read::<String, _>(2).unwrap(), header);
            assert_eq!(rows.read::<i64, _>(3).unwrap(), rewrite_enabled);
            assert_eq!(rows.read::<i64, _>(4).unwrap(), header_enabled);
        }
        assert_eq!(rows.next().unwrap(), sqlite::State::Done);
    }

    #[test]
    fn migration_converts_access_logs_to_nullable_paths() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE gruxi (gruxi_key TEXT, gruxi_value TEXT);
             INSERT INTO gruxi VALUES ('schema_version', '14');
             CREATE TABLE sites (id TEXT PRIMARY KEY, access_log_enabled BOOLEAN NOT NULL, access_log_file TEXT NOT NULL);
             INSERT INTO sites VALUES ('enabled', 1, 'enabled.log'), ('disabled', 0, 'old.log');
             CREATE TABLE binding_sites (site_id TEXT REFERENCES sites(id) ON DELETE CASCADE);
             INSERT INTO binding_sites VALUES ('enabled');"
        ).unwrap();
        migrate_db_helper(&connection, 14, 15, migrate_db_14_to_15).unwrap();
        assert!(connection.prepare("SELECT access_log_enabled FROM sites").is_err());
        let mut rows = connection.prepare("SELECT id, access_log_file FROM sites ORDER BY id").unwrap();
        assert_eq!(rows.next().unwrap(), sqlite::State::Row);
        assert_eq!(rows.read::<String, _>(0).unwrap(), "disabled");
        assert_eq!(rows.read::<Option<String>, _>(1).unwrap(), None);
        assert_eq!(rows.next().unwrap(), sqlite::State::Row);
        assert_eq!(rows.read::<String, _>(0).unwrap(), "enabled");
        assert_eq!(rows.read::<Option<String>, _>(1).unwrap(), Some("enabled.log".to_string()));
        assert_eq!(rows.next().unwrap(), sqlite::State::Done);
        let mut relation = connection.prepare("SELECT site_id FROM binding_sites").unwrap();
        assert_eq!(relation.next().unwrap(), sqlite::State::Row);
        assert_eq!(relation.read::<String, _>(0).unwrap(), "enabled");
    }

    #[test]
    fn migration_copies_cache_settings_for_each_site_and_removes_only_old_keys() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute(
            "CREATE TABLE gruxi (gruxi_key TEXT, gruxi_value TEXT);
             INSERT INTO gruxi VALUES ('schema_version', '13');
             CREATE TABLE sites (id TEXT PRIMARY KEY);
             INSERT INTO sites VALUES ('a'), ('b');
             CREATE TABLE server_settings (setting_key TEXT, setting_value TEXT);
             INSERT INTO server_settings VALUES
                ('caching_is_short_lived_caches_allowed', 'true'),
                ('http_caching_enabled_caching', 'false'),
                ('file_cache_is_enabled', 'false'),
                ('file_cache_cache_item_size', '17'),
                ('file_cache_max_size_per_file', '12345'),
                ('file_cache_max_item_lifetime', '42'),
                ('max_body_size', '1024');"
        ).unwrap();
        migrate_db_helper(&connection, 13, 14, migrate_db_13_to_14).unwrap();
        let mut rows = connection.prepare(
            "SELECT id, is_short_lived_caches_allowed, http_caching_is_enabled, file_cache_is_enabled,
                    file_cache_cache_item_size, file_cache_max_size_per_file, file_cache_max_item_lifetime
             FROM sites ORDER BY id"
        ).unwrap();
        for id in ["a", "b"] {
            assert_eq!(rows.next().unwrap(), sqlite::State::Row);
            assert_eq!(rows.read::<String, _>(0).unwrap(), id);
            assert_eq!(rows.read::<i64, _>(1).unwrap(), 1);
            for index in 2..=3 { assert_eq!(rows.read::<i64, _>(index).unwrap(), 0); }
            assert_eq!(rows.read::<i64, _>(4).unwrap(), 17);
            assert_eq!(rows.read::<i64, _>(5).unwrap(), 12345);
            assert_eq!(rows.read::<i64, _>(6).unwrap(), 42);
        }
        assert_eq!(rows.next().unwrap(), sqlite::State::Done);
        let mut remaining = connection.prepare("SELECT setting_key FROM server_settings").unwrap();
        assert_eq!(remaining.next().unwrap(), sqlite::State::Row);
        assert_eq!(remaining.read::<String, _>(0).unwrap(), "max_body_size");
        assert_eq!(remaining.next().unwrap(), sqlite::State::Done);
    }

    #[test]
    fn invalid_cache_migration_rolls_back() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute(
            "CREATE TABLE gruxi (gruxi_key TEXT, gruxi_value TEXT);
             INSERT INTO gruxi VALUES ('schema_version', '13');
             CREATE TABLE sites (id TEXT PRIMARY KEY);
             INSERT INTO sites VALUES ('a');
             CREATE TABLE server_settings (setting_key TEXT, setting_value TEXT);
             INSERT INTO server_settings VALUES ('file_cache_cache_item_size', 'invalid');"
        ).unwrap();
        assert!(migrate_db_helper(&connection, 13, 14, migrate_db_13_to_14).is_err());
        assert!(connection.prepare("SELECT file_cache_is_enabled FROM sites").is_err());
        let mut version = connection.prepare("SELECT gruxi_value FROM gruxi").unwrap();
        assert_eq!(version.next().unwrap(), sqlite::State::Row);
        assert_eq!(version.read::<String, _>(0).unwrap(), "13");
        let mut setting = connection.prepare("SELECT setting_value FROM server_settings").unwrap();
        assert_eq!(setting.next().unwrap(), sqlite::State::Row);
        assert_eq!(setting.read::<String, _>(0).unwrap(), "invalid");
    }

    #[test]
    fn failed_intermediate_migration_keeps_last_committed_version() {
        let connection = sqlite::open(":memory:").unwrap();
        connection
            .execute("CREATE TABLE gruxi (gruxi_key TEXT, gruxi_value TEXT); INSERT INTO gruxi VALUES ('schema_version', '10');")
            .unwrap();
        connection.execute("CREATE TABLE bindings (id TEXT); CREATE TABLE php_cgi_handlers (id TEXT);").unwrap();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply_migrations(&connection, 10)));
        assert!(result.is_err());
        let mut version = connection.prepare("SELECT gruxi_value FROM gruxi WHERE gruxi_key = 'schema_version'").unwrap();
        assert_eq!(version.next().unwrap(), sqlite::State::Row);
        assert_eq!(version.read::<String, _>(0).unwrap(), "11");
        assert!(connection.prepare("SELECT protocol FROM bindings").is_ok());
    }

    #[test]
    fn migration_11_to_12_removes_only_managed_system_timeout() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection.execute("UPDATE gruxi SET gruxi_value = '11' WHERE gruxi_key = 'schema_version'").unwrap();
        connection.execute("DROP TABLE php_cgi_handlers").unwrap();
        connection.execute("CREATE TABLE php_cgi_handlers (id TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '', request_timeout INTEGER NOT NULL DEFAULT 30, concurrent_threads INTEGER NOT NULL DEFAULT 0, executable TEXT NOT NULL DEFAULT '')").unwrap();
        connection.execute("INSERT INTO php_cgi_handlers (id, name, request_timeout, concurrent_threads, executable) VALUES ('handler', 'PHP', 75, 4, 'php-cgi.exe')").unwrap();
        connection.execute("INSERT INTO php_processors (id, request_timeout) VALUES ('processor', 90)").unwrap();

        migrate_db_helper(&connection, 11, 12, migrate_db_11_to_12).unwrap();

        assert!(connection.prepare("SELECT request_timeout FROM php_cgi_handlers").is_err());
        let mut handler = connection.prepare("SELECT id, name, concurrent_threads, executable FROM php_cgi_handlers").unwrap();
        assert_eq!(handler.next().unwrap(), sqlite::State::Row);
        assert_eq!(handler.read::<String, _>(0).unwrap(), "handler");
        assert_eq!(handler.read::<String, _>(1).unwrap(), "PHP");
        assert_eq!(handler.read::<i64, _>(2).unwrap(), 4);
        assert_eq!(handler.read::<String, _>(3).unwrap(), "php-cgi.exe");
        assert_eq!(handler.next().unwrap(), sqlite::State::Done);
        let mut processor = connection.prepare("SELECT request_timeout FROM php_processors WHERE id = 'processor'").unwrap();
        assert_eq!(processor.next().unwrap(), sqlite::State::Row);
        assert_eq!(processor.read::<i64, _>(0).unwrap(), 90);
        let mut version = connection.prepare("SELECT gruxi_value FROM gruxi WHERE gruxi_key = 'schema_version'").unwrap();
        assert_eq!(version.next().unwrap(), sqlite::State::Row);
        assert_eq!(version.read::<String, _>(0).unwrap(), "12");
    }

    #[test]
    fn failed_migration_does_not_update_version() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection.execute("UPDATE gruxi SET gruxi_value = '11' WHERE gruxi_key = 'schema_version'").unwrap();

        assert!(migrate_db_helper(&connection, 11, 12, migrate_db_11_to_12).is_err());
        let mut version = connection.prepare("SELECT gruxi_value FROM gruxi WHERE gruxi_key = 'schema_version'").unwrap();
        assert_eq!(version.next().unwrap(), sqlite::State::Row);
        assert_eq!(version.read::<String, _>(0).unwrap(), "11");
    }
}
