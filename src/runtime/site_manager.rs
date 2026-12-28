use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::sync::watch;

use crate::{
    admin_portal::init::{get_admin_portal_binding, get_admin_portal_site},
    config::{admin_portal::AdminPortal, binding::Binding, binding_site_relation::BindingSiteRelationship, core::Core, site::Site},
    core::database_connection::get_database_connection,
    database::data::site_db::load_sites_from_db,
    error::{
        gruxi_error::GruxiError,
        gruxi_error_enums::{DatabaseError, GruxiErrorKind, GruxiRuntimeError::RequestHandling, SiteError},
    },
    http::{request_handlers::processors::processor_manager::ProcessorManager, site_match::site_matcher::SiteIndex},
    runtime::{binding_manager::BindingManager, configuration_manager::get_configuration_manager},
    telemetry::init::{get_telemetry_binding, get_telemetry_site},
    warn,
};

pub struct SiteRuntime {
    pub site: Site,
    pub processors: Arc<ProcessorManager>,
    pub extra_headers: Vec<(http::HeaderName, http::HeaderValue)>,
}

impl SiteRuntime {
    pub fn new(mut site: Site) -> Self {
        site.rebuild_file_cache(&get_configuration_manager().get_core().load().gzip);
        for handler in &mut site.request_handlers {
            handler.processor.initialize();
        }
        let processors = Arc::new(ProcessorManager::from_site(&site));
        Self::with_processors(site, processors)
    }

    fn with_processors(site: Site, processors: Arc<ProcessorManager>) -> Self {
        let extra_headers = site
            .header_config
            .iter()
            .flat_map(|config| &config.extra_headers)
            .filter_map(|header| {
                let name = http::HeaderName::from_bytes(header.key.as_bytes()).ok()?;
                let value = http::HeaderValue::from_str(&header.value).ok()?;
                Some((name, value))
            })
            .collect();
        Self { site, processors, extra_headers }
    }
}

pub struct SiteManager {
    sites: DashMap<String, Arc<ArcSwap<SiteRuntime>>>,
    // Serialize database changes and publication of site and binding snapshots.
    update_lock: Mutex<()>,
    binding_to_sites_lookup: ArcSwap<HashMap<String, Arc<SiteIndex>>>,
    changes: watch::Sender<u64>,
}

impl SiteManager {
    pub fn new() -> Self {
        Self {
            sites: DashMap::new(),
            update_lock: Mutex::new(()),
            binding_to_sites_lookup: ArcSwap::from_pointee(HashMap::new()),
            changes: watch::channel(0).0,
        }
    }

    pub fn get_sites(&self) -> Vec<Arc<SiteRuntime>> {
        self.sites.iter().map(|slot| slot.load_full()).collect()
    }

    pub fn create_site(&self, site: Site) -> Result<(), GruxiError> {
        self.change_site(site, true)
    }

    pub fn update_site(&self, site: Site) -> Result<Site, GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        let connection = get_database_connection().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        self.get_site_by_id(&site.id)?;
        self.change_site_in_connection(&connection, &self.sites, site.clone(), false)?;
        self.notify_change();
        Ok(site)
    }

    fn change_site(&self, site: Site, create: bool) -> Result<(), GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;

        let connection = get_database_connection().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        self.change_site_in_connection(&connection, &self.sites, site, create)?;
        self.notify_change();
        Ok(())
    }

    fn change_site_in_connection(&self, connection: &sqlite::Connection, sites: &DashMap<String, Arc<ArcSwap<SiteRuntime>>>, site: Site, create: bool) -> Result<(), GruxiError> {
        // If creating a new site, ensure it doesn't already exist in the current sites map
        if create && sites.contains_key(&site.id) {
            return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::Conflict)));
        }
        let previous = sites.get(&site.id).map(|slot| slot.load_full());
        let mut site = site;

        // Init the site
        site.init();

        // Rebuild the file cache
        site.rebuild_file_cache(&get_configuration_manager().get_core().load().gzip);

        // Load and initialize request handler processors for the site
        for handler in &mut site.request_handlers {
            handler.processor.initialize();
        }

        // Check if the processors for the site have changed compared to the previous version
        let same_processors = if let Some(previous) = &previous {
            let serialize = |site: &Site| {
                serde_json::to_vec(&site.request_handlers.iter().map(|handler| &handler.processor).collect::<Vec<_>>())
                    .map_err(|error| GruxiError::new(GruxiErrorKind::Internal("failed to compare site processors"), error.to_string()))
            };
            serialize(&site)? == serialize(&previous.site)?
        } else {
            false
        };
        let processors = match previous {
            Some(previous) if same_processors => Arc::clone(&previous.processors),
            _ => Arc::new(ProcessorManager::from_site(&site)),
        };

        // Create a new SiteRuntime instance with the site and its processors
        let runtime = SiteRuntime::with_processors(site, processors);
        runtime.site.save_in_connection(connection, create)?;
        if let Some(slot) = sites.get(&runtime.site.id) {
            let site_id = runtime.site.id.clone();
            slot.store(Arc::new(runtime));
            self.rebuild_site_indexes(|index| index.sites().iter().any(|slot| slot.load().site.id == site_id));
        } else {
            sites.insert(runtime.site.id.clone(), Arc::new(ArcSwap::from_pointee(runtime)));
        }
        Ok(())
    }

    pub fn delete_site(&self, id: &str) -> Result<(), GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        let connection = get_database_connection().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        self.delete_site_in_connection(&connection, &self.sites, id)
    }

    fn delete_site_in_connection(&self, connection: &sqlite::Connection, sites: &DashMap<String, Arc<ArcSwap<SiteRuntime>>>, id: &str) -> Result<(), GruxiError> {
        Site::delete(connection, id)?;
        sites.remove(id);
        self.notify_change();
        Ok(())
    }

    pub fn init(&mut self) -> Result<(), GruxiError> {
        let connection = get_database_connection().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        match self.load_sites_from_connection(&connection) {
            Ok(_) => (),
            Err(e) => {
                warn!("Failed to load all sites: {:?}", e);
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn get_site_for_request(&self, binding_id: &str, hostname: &str) -> Result<Arc<SiteRuntime>, GruxiError> {
        let lookup = self.binding_to_sites_lookup.load();
        lookup
            .get(binding_id)
            .and_then(|sites| sites.find(hostname))
            .ok_or_else(|| GruxiError::new_with_kind_only(GruxiErrorKind::Runtime(RequestHandling)))
    }

    pub fn get_site_by_id(&self, site_id: &str) -> Result<Arc<SiteRuntime>, GruxiError> {
        self.sites
            .get(site_id)
            .map(|site| site.load_full())
            .ok_or_else(|| GruxiError::new(GruxiErrorKind::Site(SiteError::NotFound), format!("Site '{}' not found", site_id)))
    }

    pub fn get_sites_for_binding(&self, binding_id: &str) -> Vec<Arc<SiteRuntime>> {
        let lookup = self.binding_to_sites_lookup.load();
        lookup.get(binding_id).into_iter().flat_map(|index| index.sites()).map(|site| site.load_full()).collect()
    }

    fn rebuild_site_indexes(&self, affected: impl Fn(&SiteIndex) -> bool) {
        let mut lookup = (**self.binding_to_sites_lookup.load()).clone();
        for index in lookup.values_mut() {
            if affected(index) {
                *index = Arc::new(SiteIndex::new(index.sites().to_vec()));
            }
        }
        self.binding_to_sites_lookup.store(Arc::new(lookup));
    }

    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn notify_change(&self) {
        self.changes.send_modify(|version| *version = version.wrapping_add(1));
    }

    pub fn notify_bindings_changed(&self) {
        self.notify_change();
    }

    pub(crate) fn refresh_caches(&self, gzip: &crate::config::gzip::Gzip) -> Result<(), GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        for slot in self.sites.iter() {
            let previous = slot.load_full();
            let mut site = previous.site.clone();
            site.rebuild_file_cache(gzip);
            slot.store(Arc::new(SiteRuntime::with_processors(site, Arc::clone(&previous.processors))));
        }
        self.rebuild_site_indexes(|_| true);
        Ok(())
    }

    pub(crate) fn update_telemetry(&self, bindings: &mut BindingManager, binding: Binding, core: &Core) -> Result<(), GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        let running = bindings.get_binding_runtimes().iter().find(|runtime| runtime.binding.id == binding.id);
        let enabled = core.telemetry.bearer_token.is_some();
        if running.is_some_and(|runtime| !runtime.binding.is_telemetry) {
            if !enabled {
                return Ok(());
            }
            return Err(GruxiError::new(GruxiErrorKind::Internal("telemetry binding ID in use"), binding.id));
        }
        let running = running.is_some();
        if enabled == running {
            return Ok(());
        }

        let mut lookup = (**self.binding_to_sites_lookup.load()).clone();
        if enabled {
            let site = get_telemetry_site(&core.admin_portal);
            let site_id = site.id.clone();
            let slot = Arc::new(ArcSwap::from_pointee(SiteRuntime::new(site)));
            self.sites.insert(site_id.clone(), Arc::clone(&slot));
            lookup.insert(binding.id.clone(), Arc::new(SiteIndex::new(vec![slot])));
            self.binding_to_sites_lookup.store(Arc::new(lookup));
            if let Err(error) = bindings.add_binding(binding.clone()) {
                let mut lookup = (**self.binding_to_sites_lookup.load()).clone();
                lookup.remove(&binding.id);
                self.binding_to_sites_lookup.store(Arc::new(lookup));
                self.sites.remove(&site_id);
                return Err(error);
            }
        } else {
            bindings.remove_binding(&binding.id);
            if let Some(index) = lookup.remove(&binding.id) {
                for slot in index.sites() {
                    self.sites.remove(&slot.load().site.id);
                }
            }
            self.binding_to_sites_lookup.store(Arc::new(lookup));
        }
        self.notify_change();
        Ok(())
    }

    pub fn refresh_admin_tls(&self, admin: &AdminPortal) -> Result<(), GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        self.refresh_admin_tls_locked(admin)?;
        self.notify_change();
        Ok(())
    }

    fn refresh_admin_tls_locked(&self, admin: &AdminPortal) -> Result<(), GruxiError> {
        let lookup = self.binding_to_sites_lookup.load();
        let admin_id = get_admin_portal_binding().id;
        let telemetry_id = get_telemetry_binding().id;
        let admin_slots = lookup
            .get(&admin_id)
            .map(|index| index.sites())
            .filter(|slots| slots.len() == 1)
            .ok_or_else(|| GruxiError::new(GruxiErrorKind::Internal("admin site missing from runtime"), admin_id))?;
        for slot in admin_slots.iter().chain(lookup.get(&telemetry_id).into_iter().flat_map(|index| index.sites())) {
            let previous = slot.load_full();
            let mut site = previous.site.clone();
            admin.apply_site_tls(&mut site);
            slot.store(Arc::new(SiteRuntime::with_processors(site, Arc::clone(&previous.processors))));
        }
        self.rebuild_site_indexes(|index| {
            index.sites().iter().any(|slot| {
                admin_slots.iter().any(|admin_slot| Arc::ptr_eq(admin_slot, slot))
                    || lookup.get(&telemetry_id).is_some_and(|telemetry| telemetry.sites().iter().any(|entry| Arc::ptr_eq(entry, slot)))
            })
        });
        Ok(())
    }

    pub fn get_binding_ids_for_site(&self, site_id: &str) -> Result<Vec<String>, GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        let connection = get_database_connection().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        Self::binding_ids_in_connection(&connection, site_id)
    }

    fn binding_ids_in_connection(connection: &sqlite::Connection, site_id: &str) -> Result<Vec<String>, GruxiError> {
        if !Site::exists(connection, site_id)? {
            return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::NotFound)));
        }
        let query = || -> Result<Vec<String>, sqlite::Error> {
            let mut statement = connection.prepare("SELECT binding_id FROM binding_sites WHERE site_id = ? ORDER BY binding_id")?;
            statement.bind((1, site_id))?;
            let mut ids = Vec::new();
            while let sqlite::State::Row = statement.next()? {
                ids.push(statement.read(0)?);
            }
            Ok(ids)
        };
        query().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), e.to_string()))
    }

    pub fn change_relationship(&self, site_id: &str, binding_id: &str, attach: bool) -> Result<(), GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        let connection = get_database_connection().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        self.change_relationship_in_connection(&connection, &self.sites, site_id, binding_id, attach)
    }

    fn change_relationship_in_connection(
        &self,
        connection: &sqlite::Connection,
        sites: &DashMap<String, Arc<ArcSwap<SiteRuntime>>>,
        site_id: &str,
        binding_id: &str,
        attach: bool,
    ) -> Result<(), GruxiError> {
        let operation = || -> Result<(), GruxiError> {
            if !Site::exists(connection, site_id)? {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::NotFound)));
            }
            let mut exists = connection.prepare("SELECT EXISTS(SELECT 1 FROM bindings WHERE id = ?)").map_err(db_error)?;
            exists.bind((1, binding_id)).map_err(db_error)?;
            exists.next().map_err(db_error)?;
            if exists.read::<i64, _>(0).map_err(db_error)? == 0 {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::BindingNotFound)));
            }
            drop(exists);
            let site = sites
                .get(site_id)
                .map(|site| Arc::clone(site.value()))
                .ok_or_else(|| GruxiError::new(GruxiErrorKind::Internal("site missing from runtime"), site_id.to_string()))?;
            let sql = if attach {
                "INSERT INTO binding_sites (binding_id, site_id) VALUES (?, ?) ON CONFLICT(binding_id, site_id) DO NOTHING"
            } else {
                "DELETE FROM binding_sites WHERE binding_id = ? AND site_id = ?"
            };
            let mut statement = connection.prepare(sql).map_err(db_error)?;
            statement.bind((1, binding_id)).map_err(db_error)?;
            statement.bind((2, site_id)).map_err(db_error)?;
            statement.next().map_err(db_error)?;
            let mut lookup = (**self.binding_to_sites_lookup.load()).clone();
            let mut entries = lookup.get(binding_id).map_or_else(Vec::new, |index| index.sites().to_vec());
            if attach {
                if !entries.iter().any(|entry| entry.load().site.id == site_id) {
                    entries.push(site);
                }
            } else {
                entries.retain(|entry| entry.load().site.id != site_id);
            }
            lookup.insert(binding_id.to_string(), Arc::new(SiteIndex::new(entries)));
            self.binding_to_sites_lookup.store(Arc::new(lookup));
            self.notify_change();
            Ok(())
        };
        operation()
    }

    pub fn delete_binding(&self, binding: &Binding) -> Result<(), GruxiError> {
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        binding.delete()?;
        let mut lookup = (**self.binding_to_sites_lookup.load()).clone();
        lookup.remove(&binding.id);
        self.binding_to_sites_lookup.store(Arc::new(lookup));
        self.notify_change();
        Ok(())
    }

    pub fn record_generated_tls_paths(&self, original: &Arc<SiteRuntime>, owner: &str, cert_path: &str, key_path: &str, hostnames: &str) -> Result<(), GruxiError> {
        let configuration = get_configuration_manager();
        let _core_guard = configuration.lock_core_updates()?;
        let _guard = self
            .update_lock
            .lock()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Internal("site manager lock poisoned"), e.to_string()))?;
        let slot = self
            .sites
            .get(&original.site.id)
            .map(|slot| Arc::clone(slot.value()))
            .ok_or_else(|| GruxiError::new(GruxiErrorKind::Internal("site missing from runtime"), original.site.id.clone()))?;
        if !Arc::ptr_eq(&slot.load_full(), original) {
            return Err(GruxiError::new(GruxiErrorKind::Internal("site changed during certificate generation"), original.site.id.clone()));
        }
        let connection = get_database_connection().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        let mut statement = connection.prepare("INSERT INTO generated_tls_certificates (owner, cert_path, key_path, hostnames) VALUES (?, ?, ?, ?) ON CONFLICT(owner) DO UPDATE SET cert_path=excluded.cert_path, key_path=excluded.key_path, hostnames=excluded.hostnames").map_err(db_error)?;
        statement.bind((1, owner)).map_err(db_error)?;
        statement.bind((2, cert_path)).map_err(db_error)?;
        statement.bind((3, key_path)).map_err(db_error)?;
        statement.bind((4, hostnames)).map_err(db_error)?;
        statement.next().map_err(db_error)?;
        self.notify_change();
        Ok(())
    }

    fn load_sites_from_connection(&mut self, connection: &sqlite::Connection) -> Result<(), GruxiError> {
        let mut sites = match load_sites_from_db(connection) {
            Ok(sites) => sites,
            Err(e) => {
                return Err(GruxiError::new(
                    GruxiErrorKind::Database(DatabaseError::QueryFailed),
                    format!("Failed to load sites from database: {}", e),
                ));
            }
        };

        // Also add the admin portal site
        let admin_site = get_admin_portal_site();
        let admin_site_id = admin_site.id.clone();
        sites.push(admin_site);

        // Telemetry site is runtime-only as well, and only active when a bearer token is configured
        let core = get_configuration_manager().get_core().load_full();
        let telemetry_site = if core.telemetry.bearer_token.is_some() {
            Some(get_telemetry_site(&core.admin_portal))
        } else {
            None
        };
        let telemetry_site_id = telemetry_site.as_ref().map(|site| site.id.clone());
        if let Some(site) = telemetry_site {
            sites.push(site);
        }

        // For each site, we add it a hashmap with site id being the key
        for mut site in sites {
            site.init();
            let site_runtime = SiteRuntime::new(site);
            self.sites.insert(site_runtime.site.id.clone(), Arc::new(ArcSwap::new(Arc::new(site_runtime))));
        }

        // Now we load the binding<>site relationship, so we known which requests should be routed to which site
        let mut relationships = match self.get_sites_bindings_from_db(connection) {
            Ok(rels) => rels,
            Err(e) => {
                return Err(GruxiError::new(
                    GruxiErrorKind::Database(DatabaseError::QueryFailed),
                    format!("Failed to load binding-site relationships from database: {}", e),
                ));
            }
        };

        // Also add the admin portal site to the relationships
        relationships.push(BindingSiteRelationship {
            binding_id: get_admin_portal_binding().id,
            site_id: admin_site_id,
        });

        if let Some(site_id) = telemetry_site_id {
            relationships.push(BindingSiteRelationship {
                binding_id: get_telemetry_binding().id,
                site_id,
            });
        }

        self.add_site_relationships(relationships);

        Ok(())
    }

    fn add_site_relationships(&mut self, relationships: Vec<BindingSiteRelationship>) {
        let mut lookup = (**self.binding_to_sites_lookup.load()).clone();
        let mut grouped: HashMap<String, Vec<Arc<ArcSwap<SiteRuntime>>>> = HashMap::new();
        for rel in relationships {
            if let Some(site_runtime) = self.sites.get(&rel.site_id) {
                grouped.entry(rel.binding_id).or_default().push(Arc::clone(site_runtime.value()));
            } else {
                warn!("Binding with ID {} has no associated site with ID {} - skipping", rel.binding_id, rel.site_id);
            }
        }
        for (binding_id, added) in grouped {
            let mut sites = lookup.get(&binding_id).map_or_else(Vec::new, |index| index.sites().to_vec());
            sites.extend(added);
            lookup.insert(binding_id, Arc::new(SiteIndex::new(sites)));
        }
        self.binding_to_sites_lookup.store(Arc::new(lookup));
    }

    fn get_sites_bindings_from_db(&self, connection: &sqlite::Connection) -> Result<Vec<BindingSiteRelationship>, sqlite::Error> {
        let mut relationships = Vec::new();
        let mut statement = connection.prepare("SELECT binding_id, site_id FROM binding_sites")?;
        while let sqlite::State::Row = statement.next()? {
            let binding_id: String = statement.read(0)?;
            let site_id: String = statement.read(1)?;
            relationships.push(BindingSiteRelationship { binding_id, site_id });
        }
        Ok(relationships)
    }
}

impl Default for SiteManager {
    fn default() -> Self {
        Self::new()
    }
}

fn db_error(error: sqlite::Error) -> GruxiError {
    GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), error.to_string())
}

static SITE_MANAGER_SINGLETON: OnceLock<SiteManager> = OnceLock::new();

pub fn get_site_manager() -> &'static SiteManager {
    SITE_MANAGER_SINGLETON.get_or_init(|| {
        let mut site_manager = SiteManager::new();
        match site_manager.init() {
            Ok(_) => {}
            Err(e) => panic!("Failed to initialize site manager: {:?}", e),
        }
        site_manager
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::header::{HeaderConfig, HeaderKV};
    use crate::database::database_schema::DatabaseSchema;
    use crate::runtime::configuration_manager::ConfigurationManager;
    use std::time::Duration;

    fn insert_test_site(connection: &sqlite::Connection) {
        let mut site = Site::new();
        site.id = "site-1".into();
        site.hostnames = vec!["example.com".into()];
        site.save_in_connection(connection, true).unwrap();
    }

    #[test]
    fn header_feature_is_applied_to_runtime_snapshots() {
        let mut site = Site::new();
        site.header_config = Some(HeaderConfig {
            extra_headers: vec![HeaderKV {
                key: "X-Test".into(),
                value: "enabled".into(),
            }],
        });
        let enabled = SiteRuntime::new(site.clone());
        assert_eq!(enabled.extra_headers.len(), 1);
        assert_eq!(enabled.extra_headers[0].0, "x-test");
        assert_eq!(enabled.extra_headers[0].1, "enabled");
        site.header_config = None;
        let disabled = SiteRuntime::new(site);
        assert!(disabled.extra_headers.is_empty());
        assert_eq!(enabled.extra_headers.len(), 1);
    }

    #[test]
    fn site_cache_lifecycle_follows_site_and_gzip_updates() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        let manager = SiteManager::new();
        let first = Site::new();
        let second = Site::new();
        manager.change_site_in_connection(&connection, &manager.sites, first.clone(), true).unwrap();
        manager.change_site_in_connection(&connection, &manager.sites, second.clone(), true).unwrap();
        let original = manager.get_site_by_id(&first.id).unwrap();
        let other = manager.get_site_by_id(&second.id).unwrap();
        assert!(!Arc::ptr_eq(&original.site.file_cache, &other.site.file_cache));

        let mut updated = original.site.clone();
        updated.hostnames = vec!["changed.example".into()];
        manager.change_site_in_connection(&connection, &manager.sites, updated.clone(), false).unwrap();
        let updated_site = manager.get_site_by_id(&first.id).unwrap();
        assert!(!Arc::ptr_eq(&original.site.file_cache, &updated_site.site.file_cache));
        updated.http_caching_config = Some(crate::config::http_caching::HttpCaching::new());
        manager.change_site_in_connection(&connection, &manager.sites, updated, false).unwrap();
        let changed_cache = manager.get_site_by_id(&first.id).unwrap();
        assert!(!Arc::ptr_eq(&updated_site.site.file_cache, &changed_cache.site.file_cache));
        assert!(Arc::ptr_eq(&other.site.file_cache, &manager.get_site_by_id(&second.id).unwrap().site.file_cache));

        manager.refresh_caches(&crate::config::gzip::Gzip::new()).unwrap();
        assert!(!Arc::ptr_eq(&changed_cache.site.file_cache, &manager.get_site_by_id(&first.id).unwrap().site.file_cache));
        assert!(!Arc::ptr_eq(&other.site.file_cache, &manager.get_site_by_id(&second.id).unwrap().site.file_cache));
    }

    #[tokio::test]
    async fn disabling_file_cache_uses_short_lived_defaults() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        let manager = SiteManager::new();
        let mut original = Site::new();
        let mut file_cache = crate::config::file_cache::FileCache::new();
        file_cache.cache_item_size = 27;
        file_cache.cache_max_size_per_file = 3;
        original.file_cache_config = Some(file_cache);
        original.http_caching_config = Some(crate::config::http_caching::HttpCaching::new());
        original.short_caches_config = Some(crate::config::short_caches::ShortCaches::new());
        manager.change_site_in_connection(&connection, &manager.sites, original.clone(), true).unwrap();

        let mut update = original.clone();
        update.file_cache_config = None;
        update.http_caching_config = None;
        manager.change_site_in_connection(&connection, &manager.sites, update, false).unwrap();
        let mut disabled = load_sites_from_db(&connection).unwrap().remove(0);
        assert!(disabled.file_cache_config.is_none());
        assert!(disabled.http_caching_config.is_none());
        let file = std::env::temp_dir().join(format!("gruxi-disabled-cache-defaults-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&file, "1234").unwrap();
        let runtime = manager.get_site_by_id(&original.id).unwrap();
        for _ in 0..7 {
            runtime.site.file_cache.get_file(file.to_str().unwrap()).await;
        }
        assert_eq!(runtime.site.file_cache.get_file(file.to_str().unwrap()).await.content.raw.as_deref(), Some(&b"1234"[..]));
        disabled.rebuild_file_cache(&crate::config::gzip::Gzip::new());
        assert_eq!(disabled.file_cache.get_file(file.to_str().unwrap()).await.content.raw.as_deref(), Some(&b"1234"[..]));
        disabled.short_caches_config = None;
        manager.change_site_in_connection(&connection, &manager.sites, disabled, false).unwrap();
        let runtime = manager.get_site_by_id(&original.id).unwrap();
        assert!(runtime.site.file_cache.get_file(file.to_str().unwrap()).await.content.raw.is_none());
        assert!(load_sites_from_db(&connection).unwrap().remove(0).short_caches_config.is_none());
        std::fs::remove_file(file).unwrap();
    }

    fn manager_from_connection(connection: &sqlite::Connection) -> SiteManager {
        let mut manager = SiteManager::new();
        for site in load_sites_from_db(connection).unwrap() {
            manager.sites.insert(site.id.clone(), Arc::new(ArcSwap::from_pointee(SiteRuntime::new(site))));
        }
        let relationships = manager.get_sites_bindings_from_db(connection).unwrap();
        manager.add_site_relationships(relationships);
        manager
    }

    #[test]
    fn site_deletion_notifies_only_after_success() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection.execute("INSERT INTO bindings (id, ip, port) VALUES ('binding-1', '127.0.0.1', 1234)").unwrap();
        insert_test_site(&connection);
        connection.execute("INSERT INTO binding_sites (binding_id, site_id) VALUES ('binding-1', 'site-1')").unwrap();
        let manager = manager_from_connection(&connection);
        let mut changes = manager.subscribe_changes();

        assert!(manager.delete_site_in_connection(&connection, &manager.sites, "site-1").is_err());
        assert!(manager.delete_site_in_connection(&connection, &manager.sites, "missing").is_err());
        assert!(!changes.has_changed().unwrap());
        assert!(manager.get_site_by_id("site-1").is_ok());

        manager.change_relationship_in_connection(&connection, &manager.sites, "site-1", "binding-1", false).unwrap();
        let version = *changes.borrow_and_update();
        connection
            .execute("CREATE TRIGGER reject_site_delete BEFORE DELETE ON sites BEGIN SELECT RAISE(FAIL, 'rejected'); END")
            .unwrap();
        assert!(manager.delete_site_in_connection(&connection, &manager.sites, "site-1").is_err());
        assert!(!changes.has_changed().unwrap());
        assert!(manager.get_site_by_id("site-1").is_ok());
        connection.execute("DROP TRIGGER reject_site_delete").unwrap();

        manager.delete_site_in_connection(&connection, &manager.sites, "site-1").unwrap();
        assert!(manager.get_site_by_id("site-1").is_err());
        assert!(changes.has_changed().unwrap());
        assert_eq!(*changes.borrow_and_update(), version + 1);
        assert!(!changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn core_telemetry_updates_start_stop_and_retry_listener() {
        let sites = SiteManager::new();
        let bindings = Mutex::new(BindingManager::new());
        let manager = ConfigurationManager::new();
        let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = reserved.local_addr().unwrap().port();
        let binding = Binding {
            ip: "127.0.0.1".into(),
            port,
            ..get_telemetry_binding()
        };
        let old = Core::new();
        let mut enabled = old.clone();
        enabled.telemetry.bearer_token = Some("first-token".into());
        let mut changes = sites.subscribe_changes();

        assert!(manager.apply_core_diff(&old, &enabled, &sites, &bindings, binding.clone()).is_err());
        assert!(sites.get_sites_for_binding(&binding.id).is_empty());
        assert!(bindings.lock().unwrap().get_binding_runtimes().is_empty());
        assert!(!changes.has_changed().unwrap());
        drop(reserved);

        // A retry with unchanged saved settings must still start the listener.
        manager.apply_core_diff(&enabled, &enabled, &sites, &bindings, binding.clone()).unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        let telemetry_sites = sites.get_sites_for_binding(&binding.id);
        assert_eq!(telemetry_sites.len(), 1);
        let telemetry_site_id = telemetry_sites[0].site.id.clone();
        let runtime = Arc::clone(&bindings.lock().unwrap().get_binding_runtimes()[0]);
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", port)))
            .await
            .unwrap()
            .unwrap();

        let mut rotated = enabled.clone();
        rotated.telemetry.bearer_token = Some("second-token".into());
        manager.apply_core_diff(&enabled, &rotated, &sites, &bindings, binding.clone()).unwrap();
        assert!(Arc::ptr_eq(&runtime, &bindings.lock().unwrap().get_binding_runtimes()[0]));
        assert!(!changes.has_changed().unwrap());

        manager.apply_core_diff(&rotated, &old, &sites, &bindings, binding.clone()).unwrap();
        assert!(runtime.stop_binding_token.is_cancelled());
        assert!(bindings.lock().unwrap().get_binding_runtimes().is_empty());
        assert!(sites.get_sites_for_binding(&binding.id).is_empty());
        assert!(sites.get_site_by_id(&telemetry_site_id).is_err());
        assert!(changes.has_changed().unwrap());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        manager.apply_core_diff(&old, &enabled, &sites, &bindings, binding.clone()).unwrap();
        assert_eq!(sites.get_sites_for_binding(&binding.id).len(), 1);
        manager.apply_core_diff(&enabled, &old, &sites, &bindings, binding).unwrap();
    }

    #[tokio::test]
    async fn core_acme_changes_notify_even_with_admin_and_telemetry_changes() {
        let mut sites = SiteManager::new();
        let admin_site = Site::new();
        sites.sites.insert(admin_site.id.clone(), Arc::new(ArcSwap::from_pointee(SiteRuntime::new(admin_site.clone()))));
        sites.add_site_relationships(vec![BindingSiteRelationship {
            binding_id: get_admin_portal_binding().id,
            site_id: admin_site.id,
        }]);
        let bindings = Mutex::new(BindingManager::new());
        let manager = ConfigurationManager::new();
        let binding = Binding {
            ip: "127.0.0.1".into(),
            port: 0,
            ..get_telemetry_binding()
        };
        let old = Core::new();
        let mut updated = old.clone();
        updated.admin_portal.domain_name = "admin.example.com".into();
        updated.admin_portal.tls_automatic_enabled = true;
        updated.telemetry.bearer_token = Some("token".into());
        let mut changes = sites.subscribe_changes();

        manager.apply_core_diff(&old, &updated, &sites, &bindings, binding.clone()).unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        assert_eq!(sites.get_sites_for_binding(&binding.id).len(), 1);
        assert_eq!(sites.get_sites_for_binding(&get_admin_portal_binding().id)[0].site.hostnames, vec!["admin.example.com"]);
        assert_eq!(sites.get_sites_for_binding(&binding.id)[0].site.hostnames, vec!["admin.example.com"]);

        let mut staging = updated.clone();
        staging.tls_settings.use_staging_server = !updated.tls_settings.use_staging_server;
        manager.apply_core_diff(&updated, &staging, &sites, &bindings, binding.clone()).unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        manager.apply_core_diff(&staging, &staging, &sites, &bindings, binding.clone()).unwrap();
        assert!(!changes.has_changed().unwrap());

        let mut disabled = staging.clone();
        disabled.telemetry.bearer_token = None;
        manager.apply_core_diff(&staging, &disabled, &sites, &bindings, binding).unwrap();
        assert!(changes.has_changed().unwrap());
    }

    #[tokio::test]
    async fn failed_admin_refresh_does_not_skip_acme_notification_or_telemetry_update() {
        let sites = SiteManager::new();
        let bindings = Mutex::new(BindingManager::new());
        let manager = ConfigurationManager::new();
        let binding = Binding {
            ip: "127.0.0.1".into(),
            port: 0,
            ..get_telemetry_binding()
        };
        let old = Core::new();
        let mut updated = old.clone();
        updated.admin_portal.domain_name = "admin.example.com".into();
        updated.tls_settings.use_staging_server = true;
        updated.telemetry.bearer_token = Some("token".into());
        let changes = sites.subscribe_changes();
        assert!(manager.apply_core_diff(&old, &updated, &sites, &bindings, binding.clone()).is_err());
        assert!(changes.has_changed().unwrap());
        assert_eq!(sites.get_sites_for_binding(&binding.id).len(), 1);
        let mut disabled = updated.clone();
        disabled.telemetry.bearer_token = None;
        manager.apply_core_diff(&updated, &disabled, &sites, &bindings, binding).unwrap();
    }

    #[test]
    fn admin_tls_refresh_updates_existing_slots_and_notifies_once() {
        let mut manager = SiteManager::new();
        let mut relationships = Vec::new();
        for binding in [get_admin_portal_binding(), get_telemetry_binding()] {
            let site = Site::new();
            relationships.push(BindingSiteRelationship {
                binding_id: binding.id,
                site_id: site.id.clone(),
            });
            manager.sites.insert(site.id.clone(), Arc::new(ArcSwap::from_pointee(SiteRuntime::new(site))));
        }
        manager.add_site_relationships(relationships);
        let admin_id = get_admin_portal_binding().id;
        let telemetry_id = get_telemetry_binding().id;
        let before_admin = manager.get_sites_for_binding(&admin_id).remove(0);
        let before_telemetry = manager.get_sites_for_binding(&telemetry_id).remove(0);
        let mut changes = manager.subscribe_changes();
        let mut admin = AdminPortal {
            is_enabled: true,
            domain_name: "admin.example.com".into(),
            tls_automatic_enabled: true,
            tls_certificate_path: Some("cert.pem".into()),
            tls_key_path: Some("key.pem".into()),
            allow_unauthenticated_access: false,
        };
        manager.refresh_admin_tls(&admin).unwrap();
        assert_eq!(*changes.borrow_and_update(), 1);
        for (binding_id, before) in [(&admin_id, &before_admin), (&telemetry_id, &before_telemetry)] {
            let after = manager.get_sites_for_binding(binding_id).remove(0);
            assert_eq!(after.site.id, before.site.id);
            assert_eq!(after.site.hostnames, vec!["admin.example.com"]);
            assert!(after.site.tls_automatic_enabled);
            assert_eq!(after.site.tls_cert_path, "cert.pem");
            assert_eq!(after.site.tls_key_path, "key.pem");
            assert!(Arc::ptr_eq(&after.processors, &before.processors));
            assert_eq!(manager.get_site_for_request(binding_id, "admin.example.com").unwrap().site.id, after.site.id);
            assert!(manager.get_site_for_request(binding_id, "unknown.example").is_err());
        }
        assert_eq!(before_admin.site.hostnames, vec!["*"]);
        admin.tls_automatic_enabled = false;
        manager.refresh_admin_tls(&admin).unwrap();
        assert_eq!(*changes.borrow_and_update(), 2);
        for binding_id in [&admin_id, &telemetry_id] {
            let site = manager.get_sites_for_binding(binding_id).remove(0);
            assert_eq!(site.site.hostnames, vec!["admin.example.com", "*"]);
            assert!(!site.site.tls_automatic_enabled);
            assert_eq!(manager.get_site_for_request(binding_id, "unknown.example").unwrap().site.id, site.site.id);
        }
    }

    #[test]
    fn routing_index_tracks_site_updates_and_relationship_order() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection
            .execute("INSERT INTO bindings (id, ip, port) VALUES ('first', '127.0.0.1', 1234), ('second', '127.0.0.1', 1235)")
            .unwrap();
        let manager = SiteManager::new();
        let mut first = Site::new();
        first.hostnames = vec!["shared.example".into(), "first.example".into()];
        let mut second = Site::new();
        second.hostnames = vec!["shared.example".into()];
        let mut fallback = Site::new();
        fallback.hostnames = vec!["*".into()];
        let mut default = Site::new();
        default.hostnames = vec!["default.example".into()];
        default.is_default = true;
        for site in [&first, &second, &fallback, &default] {
            manager.change_site_in_connection(&connection, &manager.sites, site.clone(), true).unwrap();
            manager.change_relationship_in_connection(&connection, &manager.sites, &site.id, "first", true).unwrap();
        }
        manager.change_relationship_in_connection(&connection, &manager.sites, &first.id, "second", true).unwrap();
        let previous = manager.binding_to_sites_lookup.load_full();
        assert_eq!(manager.get_site_for_request("first", "shared.example").unwrap().site.id, first.id);

        first.is_enabled = false;
        manager.change_site_in_connection(&connection, &manager.sites, first.clone(), false).unwrap();
        assert_eq!(previous["first"].find("shared.example").unwrap().site.id, first.id);
        assert_eq!(manager.get_site_for_request("first", "shared.example").unwrap().site.id, second.id);
        assert_eq!(manager.get_site_for_request("first", "first.example").unwrap().site.id, fallback.id);
        assert!(manager.get_site_for_request("second", "first.example").is_err());

        first.is_enabled = true;
        first.hostnames = vec!["renamed.example".into()];
        manager.change_site_in_connection(&connection, &manager.sites, first.clone(), false).unwrap();
        assert_eq!(manager.get_site_for_request("first", "shared.example").unwrap().site.id, second.id);
        assert_eq!(manager.get_site_for_request("second", "renamed.example").unwrap().site.id, first.id);
        manager.change_relationship_in_connection(&connection, &manager.sites, &second.id, "first", false).unwrap();
        assert_eq!(manager.get_site_for_request("first", "shared.example").unwrap().site.id, fallback.id);
        fallback.is_enabled = false;
        manager.change_site_in_connection(&connection, &manager.sites, fallback, false).unwrap();
        assert_eq!(manager.get_site_for_request("first", "shared.example").unwrap().site.id, default.id);
        default.is_default = false;
        manager.change_site_in_connection(&connection, &manager.sites, default, false).unwrap();
        assert!(manager.get_site_for_request("first", "shared.example").is_err());
        manager.change_relationship_in_connection(&connection, &manager.sites, &second.id, "first", true).unwrap();
        assert_eq!(manager.get_site_for_request("first", "shared.example").unwrap().site.id, second.id);

        manager.refresh_caches(&crate::config::gzip::Gzip::new()).unwrap();
        assert!(Arc::ptr_eq(
            &manager.get_site_for_request("second", "renamed.example").unwrap(),
            &manager.get_site_by_id(&first.id).unwrap()
        ));
    }

    #[test]
    fn admin_tls_refresh_does_not_create_absent_telemetry_site() {
        let mut manager = SiteManager::new();
        let site = Site::new();
        manager.sites.insert(site.id.clone(), Arc::new(ArcSwap::from_pointee(SiteRuntime::new(site.clone()))));
        manager.add_site_relationships(vec![BindingSiteRelationship {
            binding_id: get_admin_portal_binding().id,
            site_id: site.id,
        }]);
        let admin = AdminPortal {
            is_enabled: true,
            domain_name: String::new(),
            tls_automatic_enabled: false,
            tls_certificate_path: None,
            tls_key_path: None,
            allow_unauthenticated_access: false,
        };
        manager.refresh_admin_tls(&admin).unwrap();
        assert!(manager.get_sites_for_binding(&get_telemetry_binding().id).is_empty());
    }

    #[test]
    fn site_reads_do_not_wait_for_update_lock() {
        let mut manager = SiteManager::new();
        let site = Site::new();
        let id = site.id.clone();
        manager.sites.insert(id.clone(), Arc::new(ArcSwap::from_pointee(SiteRuntime::new(site))));
        manager.add_site_relationships(vec![BindingSiteRelationship {
            binding_id: "binding".into(),
            site_id: id.clone(),
        }]);
        let manager = Arc::new(manager);
        let guard = manager.update_lock.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = Arc::clone(&manager);
        let handle = std::thread::spawn(move || {
            sender.send((reader.get_site_by_id(&id).is_ok(), reader.get_sites().len(), reader.get_site_for_request("binding", "example.com").is_ok())).unwrap();
        });
        let result = receiver.recv_timeout(std::time::Duration::from_secs(2));
        drop(guard);
        handle.join().unwrap();
        assert_eq!(result.unwrap(), (true, 1, true));
    }

    #[test]
    fn relationship_changes_share_runtime_slots_and_leave_failed_writes_unpublished() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection.execute("INSERT INTO bindings (id, ip, port) VALUES ('binding-1', '127.0.0.1', 1234)").unwrap();
        insert_test_site(&connection);

        let manager = SiteManager::new();
        let mut site = Site::new();
        site.id = "site-1".into();
        let slot = Arc::new(ArcSwap::from_pointee(SiteRuntime::new(site.clone())));
        manager.sites.insert(site.id.clone(), Arc::clone(&slot));

        manager.change_relationship_in_connection(&connection, &manager.sites, "site-1", "binding-1", true).unwrap();
        manager.change_relationship_in_connection(&connection, &manager.sites, "site-1", "binding-1", true).unwrap();
        assert_eq!(manager.get_sites_for_binding("binding-1").len(), 1);
        site.is_enabled = false;
        slot.store(Arc::new(SiteRuntime::new(site)));
        assert!(!manager.get_sites_for_binding("binding-1")[0].site.is_enabled);

        connection
            .execute("CREATE TRIGGER reject_detach BEFORE DELETE ON binding_sites BEGIN SELECT RAISE(FAIL, 'rejected'); END")
            .unwrap();
        assert!(manager.change_relationship_in_connection(&connection, &manager.sites, "site-1", "binding-1", false).is_err());
        assert_eq!(manager.get_sites_for_binding("binding-1").len(), 1);
        assert_eq!(SiteManager::binding_ids_in_connection(&connection, "site-1").unwrap(), vec!["binding-1"]);
        connection.execute("DROP TRIGGER reject_detach").unwrap();
        manager.change_relationship_in_connection(&connection, &manager.sites, "site-1", "binding-1", false).unwrap();
        assert!(manager.get_sites_for_binding("binding-1").is_empty());
    }

    #[tokio::test]
    async fn binding_lookup_shares_site_updates() {
        let mut manager = SiteManager::new();
        let site = Site::new();
        let site_id = site.id.clone();
        manager.sites.insert(site_id.clone(), Arc::new(ArcSwap::new(Arc::new(SiteRuntime::new(site)))));
        manager.add_site_relationships(vec![
            BindingSiteRelationship {
                binding_id: "first".into(),
                site_id: site_id.clone(),
            },
            BindingSiteRelationship {
                binding_id: "second".into(),
                site_id: site_id.clone(),
            },
            BindingSiteRelationship {
                binding_id: "missing".into(),
                site_id: "unknown".into(),
            },
        ]);

        assert!(!manager.binding_to_sites_lookup.load().contains_key("missing"));
        let mut updated_site = manager.sites.get(&site_id).unwrap().load().site.clone();
        updated_site.is_enabled = false;
        manager.sites.get(&site_id).unwrap().store(Arc::new(SiteRuntime::new(updated_site)));

        for binding_id in ["first", "second"] {
            let lookup = manager.binding_to_sites_lookup.load();
            let site = lookup[binding_id].sites()[0].load();
            assert_eq!(site.site.id, site_id);
            assert!(!site.site.is_enabled);
        }
    }

    #[test]
    fn site_update_publishes_handlers_with_site_snapshot() {
        use crate::config::request_handler::{Processor, RequestHandler};
        use crate::http::request_handlers::processors::static_files_processor::StaticFileProcessor;

        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        let manager = SiteManager::new();
        let sites = &manager.sites;
        let mut site = Site::new();
        let mut handler = RequestHandler::new();
        handler.processor = Processor::Static(StaticFileProcessor::new("./www-default".into(), vec![]));
        handler.name = "before".into();
        site.request_handlers.push(handler);
        manager.change_site_in_connection(&connection, sites, site.clone(), true).unwrap();
        let original = sites.get(&site.id).unwrap().load_full();
        site.request_handlers[0].name = "after".into();
        manager.change_site_in_connection(&connection, sites, site.clone(), false).unwrap();
        let updated = sites.get(&site.id).unwrap().load_full();
        assert_eq!(original.site.request_handlers[0].name, "before");
        assert_eq!(updated.site.request_handlers[0].name, "after");
        assert!(Arc::ptr_eq(&original.processors, &updated.processors));
        if let Processor::Static(processor) = &mut site.request_handlers[0].processor {
            processor.web_root = "./www-testing".into();
        }
        manager.change_site_in_connection(&connection, sites, site.clone(), false).unwrap();
        assert!(!Arc::ptr_eq(&updated.processors, &sites.get(&site.id).unwrap().load_full().processors));
    }

    #[tokio::test]
    async fn proxy_load_balancers_follow_site_snapshots() {
        use crate::config::request_handler::{Processor, RequestHandler};
        use crate::http::request_handlers::processors::proxy_processor::ProxyProcessor;

        let mut processor = ProxyProcessor::new();
        processor.health_check_path.clear();
        processor.upstream_servers = vec!["http://old.example".into()];
        let id = processor.id.clone();
        let mut handler = RequestHandler::new();
        handler.processor = Processor::Proxy(processor);
        let mut site = Site::new();
        site.request_handlers.push(handler);
        let original = SiteRuntime::new(site.clone());
        if let Processor::Proxy(processor) = &mut site.request_handlers[0].processor {
            processor.upstream_servers = vec!["http://new.example".into()];
        }
        let updated = SiteRuntime::new(site);
        assert_eq!(original.processors.load_balancer_registry.get_next_server(&id).await.as_deref(), Some("http://old.example"));
        assert_eq!(updated.processors.load_balancer_registry.get_next_server(&id).await.as_deref(), Some("http://new.example"));
    }

    #[test]
    fn changes_preserve_relationships_and_runtime_slots() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute("PRAGMA foreign_keys=ON").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection.execute("INSERT INTO bindings (id, ip, port) VALUES ('binding-1', '127.0.0.1', 1234)").unwrap();
        insert_test_site(&connection);
        connection.execute("INSERT INTO binding_sites (binding_id, site_id) VALUES ('binding-1', 'site-1')").unwrap();

        let manager = manager_from_connection(&connection);

        let mut updated = manager.get_site_for_request("binding-1", "example.com").unwrap().site.clone();
        updated.hostnames = vec!["changed.example".into()];
        {
            let sites = &manager.sites;
            manager.change_site_in_connection(&connection, sites, updated.clone(), false).unwrap();
            assert!(matches!(
                manager.delete_site_in_connection(&connection, sites, "site-1"),
                Err(GruxiError {
                    kind: GruxiErrorKind::Site(SiteError::Referenced),
                    ..
                })
            ));
        }
        assert!(manager.get_site_for_request("binding-1", "example.com").is_err());
        assert_eq!(manager.get_site_for_request("binding-1", "changed.example").unwrap().site.id, "site-1");
        assert_eq!(load_sites_from_db(&connection).unwrap()[0].hostnames, updated.hostnames);
        assert_eq!(manager.get_sites_bindings_from_db(&connection).unwrap().len(), 1);
    }

    #[test]
    fn failed_database_change_does_not_change_runtime() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection.execute("INSERT INTO bindings (id, ip, port) VALUES ('binding-1', '127.0.0.1', 1234)").unwrap();
        insert_test_site(&connection);
        connection.execute("INSERT INTO binding_sites (binding_id, site_id) VALUES ('binding-1', 'site-1')").unwrap();
        let manager = manager_from_connection(&connection);

        connection
            .execute("CREATE TRIGGER reject_update BEFORE UPDATE ON sites BEGIN SELECT RAISE(FAIL, 'rejected'); END")
            .unwrap();
        let mut site = load_sites_from_db(&connection).unwrap().remove(0);
        site.hostnames = vec!["changed.example".into()];
        let sites = &manager.sites;
        assert!(matches!(
            manager.change_site_in_connection(&connection, sites, site, false),
            Err(GruxiError {
                kind: GruxiErrorKind::Database(DatabaseError::QueryFailed),
                ..
            })
        ));
        assert_eq!(sites.get("site-1").unwrap().load().site.hostnames, vec!["example.com"]);
        assert_eq!(load_sites_from_db(&connection).unwrap()[0].hostnames, vec!["example.com"]);
        assert_eq!(manager.get_site_for_request("binding-1", "example.com").unwrap().site.id, "site-1");
        assert!(manager.get_site_for_request("binding-1", "changed.example").is_err());
    }

    #[test]
    fn relationships_update_database_and_runtime_and_survive_reload() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute("PRAGMA foreign_keys=ON").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection
            .execute("INSERT INTO bindings (id, ip, port) VALUES ('binding-1', '127.0.0.1', 1234), ('binding-2', '127.0.0.1', 1235)")
            .unwrap();
        insert_test_site(&connection);
        let manager = manager_from_connection(&connection);

        {
            let sites = &manager.sites;
            for binding in ["binding-1", "binding-1", "binding-2"] {
                manager.change_relationship_in_connection(&connection, sites, "site-1", binding, true).unwrap();
            }
        }
        assert_eq!(SiteManager::binding_ids_in_connection(&connection, "site-1").unwrap(), vec!["binding-1", "binding-2"]);
        assert_eq!(manager.get_sites_for_binding("binding-1").len(), 1);
        assert_eq!(manager.get_site_for_request("binding-1", "example.com").unwrap().site.id, "site-1");
        let reloaded = manager_from_connection(&connection);

        assert_eq!(reloaded.get_site_for_request("binding-2", "example.com").unwrap().site.id, "site-1");

        {
            let sites = &manager.sites;
            for _ in 0..2 {
                manager.change_relationship_in_connection(&connection, sites, "site-1", "binding-1", false).unwrap();
            }
            assert!(manager.change_relationship_in_connection(&connection, sites, "site-1", "missing", true).is_err());
            assert!(manager.change_relationship_in_connection(&connection, sites, "missing", "binding-2", true).is_err());
        }
        assert!(manager.get_site_for_request("binding-1", "example.com").is_err());
        assert_eq!(manager.get_site_for_request("binding-2", "example.com").unwrap().site.id, "site-1");
        assert_eq!(SiteManager::binding_ids_in_connection(&connection, "site-1").unwrap(), vec!["binding-2"]);
    }

    #[test]
    fn failed_relationship_write_does_not_change_runtime() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection.execute("INSERT INTO bindings (id, ip, port) VALUES ('binding-1', '127.0.0.1', 1234)").unwrap();
        insert_test_site(&connection);
        let manager = manager_from_connection(&connection);

        connection
            .execute("CREATE TRIGGER reject_relation BEFORE INSERT ON binding_sites BEGIN SELECT RAISE(FAIL, 'rejected'); END")
            .unwrap();
        let sites = &manager.sites;
        assert!(manager.change_relationship_in_connection(&connection, sites, "site-1", "binding-1", true).is_err());
        assert!(manager.get_sites_for_binding("binding-1").is_empty());
        assert!(SiteManager::binding_ids_in_connection(&connection, "site-1").unwrap().is_empty());
    }
}
