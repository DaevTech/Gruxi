<script setup>
import { ref, reactive, computed, onMounted } from 'vue';
import { apiFetch } from '../api';
import { coreApi, createResourceApi, createSiteBindingApi, loadEditorResources, saveEditorResources } from '../resourceApi';
import TagInput from './TagInput.vue';

// Define props
const props = defineProps({
    user: {
        type: Object,
        required: true,
    },
    inline: {
        type: Boolean,
        default: false,
    },
    appPaths: {
        type: Object,
        default: null,
    },
});

// Define emits
const emit = defineEmits(['close']);

// State
const isLoading = ref(false);
const isSaving = ref(false);
const error = ref('');
const saveErrorMessage = ref('');
const saveErrors = ref([]);
const successMessage = ref('');
const originalConfig = ref(null);
const config = ref(null);
const bindingApi = createResourceApi('/api/bindings');
const managedSystemApi = createResourceApi('/api/managed-systems');
const siteApi = createResourceApi('/api/sites');
const relationshipApi = createSiteBindingApi();
const bindings = ref([]);
const originalBindings = ref([]);
const siteBindingStates = reactive({});
const siteBindingRequests = new Map();
const isLoadingSiteBindings = computed(() => Object.values(siteBindingStates).some((state) => state.loading));
const copy = (value) => JSON.parse(JSON.stringify(value));
const suggestedTelemetryToken = ref(Array.from(crypto.getRandomValues(new Uint8Array(32)), (b) => b.toString(16).padStart(2, '0')).join(''));

// Track which sections are expanded (all collapsed by default)
const expandedSections = reactive({
    bindings: false,
    sites: false,
    managedExternalSystems: false,
    core: false,
});

// Track which individual items are expanded
const expandedItems = reactive({
    bindings: {},
    sites: {},
    siteProcessors: {},
    siteSubsections: {},
    phpCgiHandlers: {},
    coreSubsections: {
        gzip: false,
        logging: false,
    },
});

// Check if config has unsaved changes
const hasUnsavedChanges = computed(() => {
    if (!originalConfig.value || !config.value) return false;
    return JSON.stringify(originalConfig.value) !== JSON.stringify(config.value) || JSON.stringify(originalBindings.value) !== JSON.stringify(bindings.value);
});

// Load configuration
const loadConfiguration = async () => {
    isLoading.value = true;
    error.value = '';

    try {
        const loaded = await loadEditorResources(bindingApi, siteApi, managedSystemApi);
        originalConfig.value = copy(loaded.config);
        config.value = loaded.config;
        bindings.value = loaded.bindings;
        originalBindings.value = copy(loaded.bindings);
    } catch (err) {
        console.error('Config loading error:', err);
        error.value = `Failed to load configuration: ${err.message}`;
    } finally {
        isLoading.value = false;
    }
};

// Save configuration
const saveConfiguration = async () => {
    isSaving.value = true;
    saveErrorMessage.value = '';
    saveErrors.value = [];
    successMessage.value = '';

    try {
        const addresses = new Set();
        for (const binding of bindings.value) {
            binding.ip = binding.ip.trim();
            const address = `${binding.ip}:${binding.port}`;
            if (addresses.has(address)) throw new Error(`Duplicate binding for IP/Port combination: ${address}`);
            addresses.add(address);
        }
        await saveEditorResources({
            bindingApi,
            siteApi,
            relationshipApi,
            managedSystemApi,
            originalBindings: originalBindings.value,
            bindings: bindings.value,
            originalManagedSystems: originalConfig.value.php_cgi_handlers,
            managedSystems: config.value.php_cgi_handlers,
            originalSites: originalConfig.value.sites,
            sites: config.value.sites,
            originalRelationships: originalConfig.value.binding_sites,
            relationships: config.value.binding_sites,
            onBindingSaved: (operation, binding) => {
                if (operation === 'remove') {
                    originalBindings.value = originalBindings.value.filter((item) => item.id !== binding.id);
                } else {
                    const index = originalBindings.value.findIndex((item) => item.id === binding.id);
                    if (index === -1) originalBindings.value.push(copy(binding));
                    else originalBindings.value[index] = copy(binding);
                    const draftIndex = bindings.value.findIndex((item) => item.id === binding.id);
                    bindings.value[draftIndex] = copy(binding);
                }
            },
            onManagedSystemSaved: (operation, system) => {
                if (operation === 'remove') {
                    originalConfig.value.php_cgi_handlers = originalConfig.value.php_cgi_handlers.filter((item) => item.id !== system.id);
                } else {
                    const index = originalConfig.value.php_cgi_handlers.findIndex((item) => item.id === system.id);
                    if (index === -1) originalConfig.value.php_cgi_handlers.push(copy(system));
                    else originalConfig.value.php_cgi_handlers[index] = copy(system);
                    const draftIndex = config.value.php_cgi_handlers.findIndex((item) => item.id === system.id);
                    config.value.php_cgi_handlers[draftIndex] = copy(system);
                }
            },
            onSiteSaved: (operation, site) => {
                if (operation === 'remove') {
                    originalConfig.value.sites = originalConfig.value.sites.filter((item) => item.id !== site.id);
                } else {
                    const index = originalConfig.value.sites.findIndex((item) => item.id === site.id);
                    if (index === -1) originalConfig.value.sites.push(copy(site));
                    else originalConfig.value.sites[index] = copy(site);
                    const draftIndex = config.value.sites.findIndex((item) => item.id === site.id);
                    config.value.sites[draftIndex] = copy(site);
                }
            },
            onRelationshipSaved: (operation, relation) => {
                if (operation === 'remove') {
                    originalConfig.value.binding_sites = originalConfig.value.binding_sites.filter((item) => item.site_id !== relation.site_id || item.binding_id !== relation.binding_id);
                } else {
                    originalConfig.value.binding_sites.push(copy(relation));
                }
            },
        });

        if (JSON.stringify(originalConfig.value.core) === JSON.stringify(config.value.core)) {
            successMessage.value = 'Configuration saved and applied.';
            setTimeout(() => {
                successMessage.value = '';
            }, 10000);
            return;
        }

        const saved = await coreApi.update(config.value.core);
        if (!saved || typeof saved !== 'object' || Array.isArray(saved)) throw new Error('Server did not return the saved core settings');
        originalConfig.value.core = copy(saved);
        config.value.core = saved;
        successMessage.value = 'Configuration saved and applied.';
        setTimeout(() => {
            successMessage.value = '';
        }, 10000);
    } catch (err) {
        console.error('Config saving error:', err);
        successMessage.value = ''; // Clear success message if there's an error
        saveErrorMessage.value = `Save failed: ${err.message}. Some changes may already have been saved; review the saved changes before retrying.`;
    } finally {
        isSaving.value = false;
    }
};

// Reset changes
const resetChanges = () => {
    if (originalConfig.value) {
        config.value = JSON.parse(JSON.stringify(originalConfig.value));
        bindings.value = copy(originalBindings.value);
    }
};

// Toggle section expansion
const toggleSection = (section) => {
    expandedSections[section] = !expandedSections[section];
};

// Toggle individual item expansion
const toggleBinding = (bindingIndex) => {
    if (!expandedItems.bindings[bindingIndex]) {
        expandedItems.bindings[bindingIndex] = false;
    }
    expandedItems.bindings[bindingIndex] = !expandedItems.bindings[bindingIndex];
};

const loadSiteBindings = (siteId) => {
    if (siteBindingStates[siteId]?.loaded) return Promise.resolve(true);
    if (siteBindingRequests.has(siteId)) return siteBindingRequests.get(siteId);
    if (!originalConfig.value.sites.some((site) => site.id === siteId)) {
        siteBindingStates[siteId] = { loaded: true, loading: false, error: '' };
        return Promise.resolve(true);
    }

    siteBindingStates[siteId] = { loaded: false, loading: true, error: '' };
    const request = (async () => {
        try {
            const relationships = await relationshipApi.list(siteId);
            originalConfig.value.binding_sites.push(...copy(relationships));
            const draftBindings = new Set(bindings.value.map((binding) => binding.id));
            const removedBindings = new Set(originalBindings.value.filter((binding) => !draftBindings.has(binding.id)).map((binding) => binding.id));
            config.value.binding_sites.push(...relationships.filter((relation) => !removedBindings.has(relation.binding_id)));
            siteBindingStates[siteId] = { loaded: true, loading: false, error: '' };
            return true;
        } catch (err) {
            console.error('Site bindings loading error:', err);
            siteBindingStates[siteId] = { loaded: false, loading: false, error: `Failed to load site bindings: ${err.message}` };
            return false;
        } finally {
            siteBindingRequests.delete(siteId);
        }
    })();
    siteBindingRequests.set(siteId, request);
    return request;
};

const toggleSite = (siteId) => {
    expandedItems.sites[siteId] = !expandedItems.sites[siteId];
    if (expandedItems.sites[siteId]) loadSiteBindings(siteId);
};

const togglePhpCgiHandler = (handlerIndex) => {
    if (!expandedItems.phpCgiHandlers[handlerIndex]) {
        expandedItems.phpCgiHandlers[handlerIndex] = false;
    }
    expandedItems.phpCgiHandlers[handlerIndex] = !expandedItems.phpCgiHandlers[handlerIndex];
};

const toggleSiteProcessor = (siteIndex, processorIndex) => {
    const key = `${siteIndex}-${processorIndex}`;
    if (!expandedItems.siteProcessors[key]) {
        expandedItems.siteProcessors[key] = false;
    }
    expandedItems.siteProcessors[key] = !expandedItems.siteProcessors[key];
};

// Helper functions to check if items are expanded
const isBindingExpanded = (bindingIndex) => {
    return expandedItems.bindings[bindingIndex] || false;
};

const isSiteExpanded = (siteId) => {
    return expandedItems.sites[siteId] || false;
};

const isPhpCgiHandlerExpanded = (handlerIndex) => {
    return expandedItems.phpCgiHandlers[handlerIndex] || false;
};

const isSiteProcessorExpanded = (siteIndex, processorIndex) => {
    const key = `${siteIndex}-${processorIndex}`;
    return expandedItems.siteProcessors[key] || false;
};

// Toggle site subsections (processors, TLS)
const toggleSiteSubsection = (siteIndex, subsection) => {
    const key = `${siteIndex}-${subsection}`;
    if (!expandedItems.siteSubsections[key]) {
        expandedItems.siteSubsections[key] = false;
    }
    expandedItems.siteSubsections[key] = !expandedItems.siteSubsections[key];
};

const isSiteSubsectionExpanded = (siteIndex, subsection) => {
    const key = `${siteIndex}-${subsection}`;
    return expandedItems.siteSubsections[key] || false;
};

// Toggle core subsections
const toggleCoreSubsection = (subsection) => {
    expandedItems.coreSubsections[subsection] = !expandedItems.coreSubsections[subsection];
};

const isCoreSubsectionExpanded = (subsection) => {
    return expandedItems.coreSubsections[subsection] || false;
};

const moveProcessorOrder = (siteIndex, requestHandlerId, direction) => {
    if (!config.value?.sites?.[siteIndex]) return;
    const site = config.value.sites[siteIndex];
    if (!Array.isArray(site.request_handlers) || site.request_handlers.length === 0) return;
    const currentIndex = site.request_handlers.findIndex((handler) => handler.id === requestHandlerId);
    if (currentIndex === -1) return;

    const step = direction === 'up' ? -1 : 1;
    const targetIndex = currentIndex + step;
    if (targetIndex < 0 || targetIndex >= site.request_handlers.length) return;

    const tmp = site.request_handlers[currentIndex];
    site.request_handlers[currentIndex] = site.request_handlers[targetIndex];
    site.request_handlers[targetIndex] = tmp;
};

const getSiteProcessors = (siteIndex) => {
    return config.value?.sites?.[siteIndex]?.request_handlers || [];
};

// View-model for template binding: includes the handler plus a reference to its processor config object.
// This avoids v-model needing to write through a lookup function (which Vue won't allow).
const getSiteProcessorModels = (siteIndex) => {
    const handlers = getSiteProcessors(siteIndex);
    return handlers.map((handler) => {
        const processorType = handler.processor.type;
        const staticConfig = processorType === 'static' ? handler.processor.config : null;
        const phpConfig = processorType === 'php' ? handler.processor.config : null;
        const proxyConfig = processorType === 'proxy' ? handler.processor.config : null;

        return {
            handler,
            static_config: staticConfig,
            php_config: phpConfig,
            proxy_config: proxyConfig,
        };
    });
};

// Add new binding
const addBinding = () => {
    const newId = crypto.randomUUID();
    bindings.value.push({
        id: newId,
        ip: '0.0.0.0',
        port: 80,
        is_admin: false,
        is_telemetry: false,
        is_tls: false,
        max_connections: 4096,
        protocol: 'Tcp',
    });
};

// Remove binding
const removeBinding = (index) => {
    if (bindings.value.length > index) {
        const bindingId = bindings.value[index].id;
        bindings.value.splice(index, 1);
        // Remove associated binding_sites relationships
        if (!config.value.binding_sites) {
            config.value.binding_sites = [];
        }
        config.value.binding_sites = config.value.binding_sites.filter((bs) => bs.binding_id !== bindingId);
    }
};

// Add new site
const addSite = () => {
    if (!config.value.sites) {
        config.value.sites = [];
    }
    const newId = crypto.randomUUID();

    config.value.sites.push({
        id: newId,
        hostnames: ['example.com'],
        is_default: false,
        is_enabled: true,
        tls_cert_path: '',
        tls_cert_content: '',
        tls_key_path: '',
        tls_key_content: '',
        tls_automatic_enabled: false,
        request_handlers: [],
        rewrite_config: null,
        header_config: null,
        access_log_config: null,
        force_tls: false,
        force_tls_port: 443,
        canonical_host: '',
        short_caches_config: null,
        file_cache_config: null,
        http_caching_config: null,
        rate_limit_config: null,
    });
};

const expandSiteFeatures = (site) => {
    expandedItems.siteSubsections[`${site.id}-features`] = true;
};

const addSiteFileCache = (site) => {
    if (!site.file_cache_config) {
        site.file_cache_config = {
            cache_item_size: 1000,
            cache_max_size_per_file: 1024 * 1024,
            max_item_lifetime: 60,
        };
    }
    expandSiteFeatures(site);
    expandedItems.siteSubsections[`${site.id}-configuration`] = true;
    expandedItems.siteSubsections[`${site.id}-file-cache`] = true;
};

const addSiteAccessLog = (site) => {
    site.access_log_config = { file_path: `${site.id}-access.log` };
    expandSiteFeatures(site);
    expandedItems.siteSubsections[`${site.id}-configuration`] = true;
    expandedItems.siteSubsections[`${site.id}-access-log`] = true;
};

const addSiteHttpCaching = (site) => {
    site.http_caching_config = {};
    expandSiteFeatures(site);
    expandedItems.siteSubsections[`${site.id}-configuration`] = true;
    expandedItems.siteSubsections[`${site.id}-http-caching`] = true;
};

const addSiteRateLimit = (site) => {
    site.rate_limit_config = { site_rate_limit: 1000, ip_rate_limit: 100 };
    expandSiteFeatures(site);
    expandedItems.siteSubsections[`${site.id}-configuration`] = true;
    expandedItems.siteSubsections[`${site.id}-rate-limit`] = true;
};

const addSiteRewrite = (site) => {
    site.rewrite_config = { rewrite_functions: [] };
    expandSiteFeatures(site);
    expandedItems.siteSubsections[`${site.id}-rewrite`] = true;
};

const addSiteHeaders = (site) => {
    site.header_config = { extra_headers: [] };
    expandSiteFeatures(site);
    expandedItems.siteSubsections[`${site.id}-headers`] = true;
};

const addSiteShortCaches = (site) => {
    site.short_caches_config = {};
    expandSiteFeatures(site);
    expandedItems.siteSubsections[`${site.id}-configuration`] = true;
    expandedItems.siteSubsections[`${site.id}-short-caches`] = true;
};

// Remove site
const removeSite = async (siteId) => {
    expandedItems.sites[siteId] = true;
    if (await loadSiteBindings(siteId)) {
        const index = config.value.sites.findIndex((site) => site.id === siteId);
        if (index === -1) return;
        config.value.sites.splice(index, 1);
        // Remove associated binding_sites relationships
        if (!config.value.binding_sites) {
            config.value.binding_sites = [];
        }
        config.value.binding_sites = config.value.binding_sites.filter((bs) => bs.site_id !== siteId);
        delete expandedItems.sites[siteId];
    }
};

// ========== Managed External Systems (PHP-CGI) ==========

const addPhpCgiHandler = () => {
    if (!config.value.php_cgi_handlers) {
        config.value.php_cgi_handlers = [];
    }

    const newId = crypto.randomUUID();
    config.value.php_cgi_handlers.push({
        id: newId,
        name: 'PHP X.Y.Z Handler',
        concurrent_threads: 0,
        executable: '',
    });
};

const removePhpCgiHandler = (index) => {
    if (!config.value.php_cgi_handlers || config.value.php_cgi_handlers.length <= index) return;

    const removedId = config.value.php_cgi_handlers[index].id;
    config.value.php_cgi_handlers.splice(index, 1);

    // Clear references from PHP processors that used this managed handler.
    for (const site of config.value.sites || []) {
        for (const handler of site.request_handlers || []) {
            if (handler.processor.type !== 'php') continue;
            const processor = handler.processor.config;
            if (processor.served_by_type === 'win-php-cgi' && processor.php_cgi_handler_id === removedId) {
                processor.php_cgi_handler_id = '';
            }
        }
    }
};

// ========== Core -> Server Settings ==========

// Extra headers helpers
const addExtraHeader = (site) => {
    site.header_config.extra_headers.push({ key: 'X-Header', value: 'value' });
};

const removeExtraHeader = (site, headerIndex) => {
    site.header_config.extra_headers.splice(headerIndex, 1);
};

// Get available bindings for site association
const getAvailableBindings = () => {
    return bindings.value.map((b) => ({
        id: b.id,
        label: `${b.ip}:${b.port}${b.is_admin ? ' (Admin)' : ''}${b.is_tls ? ' (TLS)' : ''}`,
    }));
};

// Get bindings associated with a site
const getSiteBindings = (siteId) => {
    if (!config.value.binding_sites) return [];
    return config.value.binding_sites.filter((bs) => bs.site_id === siteId).map((bs) => bs.binding_id);
};

// Associate site with binding
const associateSiteWithBinding = (siteId, bindingId) => {
    if (!config.value.binding_sites) {
        config.value.binding_sites = [];
    }
    // Check if association already exists
    const existingAssociation = config.value.binding_sites.find((bs) => bs.site_id === siteId && bs.binding_id === bindingId);
    if (!existingAssociation) {
        config.value.binding_sites.push({ binding_id: bindingId, site_id: siteId });
    }
};

// Disassociate site from binding
const disassociateSiteFromBinding = (siteId, bindingId) => {
    if (!config.value.binding_sites) return;
    config.value.binding_sites = config.value.binding_sites.filter((bs) => !(bs.site_id === siteId && bs.binding_id === bindingId));
};

// ========== Site Processor Management Functions ==========

// Add processor to site
const addProcessorToSite = (siteIndex, processorType) => {
    if (!config.value.sites || !config.value.sites[siteIndex]) return;

    const site = config.value.sites[siteIndex];

    // Initialize arrays if needed
    if (!site.request_handlers) {
        site.request_handlers = [];
    }
    // Create processor object with UUID
    const processorId = crypto.randomUUID();
    let newProcessor;

    let newName = '';
    if (processorType === 'static') {
        newProcessor = {
            id: processorId,
            web_root: './www-default',
            web_root_index_file_list: ['index.html'],
        };
        newName = 'Static File Processor';
    } else if (processorType === 'php') {
        newProcessor = {
            id: processorId,
            served_by_type: 'php-fpm',
            php_cgi_handler_id: '',
            fastcgi_ip_and_port: '',
            request_timeout: 30,
            local_web_root: '',
            fastcgi_web_root: '',
            server_software_spoof: '',
        };
        newName = 'PHP Processor';
    } else if (processorType === 'proxy') {
        newProcessor = {
            id: processorId,
            proxy_type: 'http',
            upstream_servers: [],
            load_balancing_strategy: 'round_robin',
            timeout_seconds: 30,
            health_check_path: '/health',
            health_check_interval_seconds: 60,
            health_check_timeout_seconds: 5,
            url_rewrites: [],
            preserve_host_header: false,
            forced_host_header: '',
            verify_tls_certificates: true,
        };
        newName = 'Proxy Processor';
    }

    // Create RequestHandler that references the processor
    const requestHandlerId = crypto.randomUUID();
    const newRequestHandler = {
        id: requestHandlerId,
        is_enabled: true,
        name: newName,
        processor: { type: processorType, config: newProcessor },
        url_match: ['*'],
    };

    site.request_handlers.push(newRequestHandler);
};

// Remove processor from site
const removeProcessorFromSite = (siteIndex, processorIndex) => {
    const processors = getSiteProcessors(siteIndex);
    if (!processors || processorIndex >= processors.length) return;

    config.value.sites[siteIndex].request_handlers.splice(processorIndex, 1);
};

// Add index file to static processor
const addIndexFileToProcessor = (siteIndex, processorIndex) => {
    const processors = getSiteProcessors(siteIndex);
    if (!processors || !processors[processorIndex]) return;

    const requestHandler = processors[processorIndex];
    if (requestHandler.processor.type === 'static') {
        const staticProcessor = requestHandler.processor.config;
        if (staticProcessor && staticProcessor.web_root_index_file_list) {
            staticProcessor.web_root_index_file_list.push('index.html');
        }
    }
};

// Remove index file from static processor
const removeIndexFileFromProcessor = (siteIndex, processorIndex, fileIndex) => {
    const processors = getSiteProcessors(siteIndex);
    if (!processors || !processors[processorIndex]) return;

    const requestHandler = processors[processorIndex];
    if (requestHandler.processor.type === 'static') {
        const staticProcessor = requestHandler.processor.config;
        if (staticProcessor && staticProcessor.web_root_index_file_list) {
            staticProcessor.web_root_index_file_list.splice(fileIndex, 1);
        }
    }
};

// MB to bytes conversion for file cache
const bytesToMb = (bytes) => {
    return Math.round((bytes / (1024 * 1024)) * 100) / 100; // Round to 2 decimal places
};

const mbToBytes = (mb) => {
    return Math.round(mb * 1024 * 1024);
};

const globalRequestBodyBufferMiB = computed({
    get: () => bytesToMb(config.value?.core?.server_settings?.global_request_body_buffer_size ?? 0),
    set: (value) => {
        if (config.value?.core?.server_settings) {
            config.value.core.server_settings.global_request_body_buffer_size = mbToBytes(value);
        }
    },
});

const serverMaxBodySizeMb = computed({
    get: () => (config.value?.core?.server_settings?.max_body_size ? bytesToMb(config.value.core.server_settings.max_body_size) : 0),
    set: (value) => {
        if (config.value?.core?.server_settings) {
            config.value.core.server_settings.max_body_size = mbToBytes(value);
        }
    },
});

// Initialize
onMounted(() => {
    loadConfiguration();
});
</script>

<template>
    <div :class="inline ? 'config-editor-inline' : 'config-editor'">
        <!-- Header -->
        <div v-if="!inline" class="config-header">
            <h2>Configuration Editor</h2>
            <div class="config-actions">
                <button @click="saveConfiguration" class="save-button" :disabled="isSaving || isLoading || isLoadingSiteBindings || !config">
                    <span v-if="isSaving">Saving...</span>
                    <span v-else>Save Configuration</span>
                </button>
                <button v-if="hasUnsavedChanges" @click="resetChanges" class="reset-button" :disabled="isSaving || isLoadingSiteBindings">Reset Changes</button>
                <button v-if="!inline" @click="emit('close')" class="close-button">Close</button>
            </div>
        </div>

        <!-- Loading State -->
        <div v-if="isLoading" class="loading-message">
            <div class="loading-spinner"></div>
            Loading configuration...
        </div>

        <!-- Error State -->
        <!-- Error State (for loading/configuration errors) -->
        <div v-else-if="error && !config" class="error-message">
            <pre v-if="error.includes('\\n')" class="error-details">{{ error }}</pre>
            <span v-else>{{ error }}</span>
            <button @click="loadConfiguration" class="retry-button">Retry</button>
        </div>

        <!-- Main Content -->
        <div v-else-if="config" class="config-form">
            <!-- Save Error message (validation/save errors) -->
            <div v-if="saveErrorMessage || (saveErrors && saveErrors.length > 0)" class="save-error-message">
                <div class="error-header">
                    <span class="error-icon">⚠️</span>
                    <strong>Configuration Save Failed</strong>
                </div>

                <ul v-if="saveErrors && saveErrors.length > 0" class="save-error-list">
                    <li v-for="(err, idx) in saveErrors" :key="idx">{{ err }}</li>
                </ul>
                <p v-if="saveErrorMessage">{{ saveErrorMessage }}</p>
                <p class="error-help">Some binding, site, or association changes may already have been saved. Review the errors before retrying.</p>
            </div>

            <!-- Success message -->
            <div v-if="successMessage" class="success-message">
                {{ successMessage }}
            </div>

            <!-- Error message for save operations -->
            <div v-if="error && config" class="form-error-message">
                <pre v-if="error.includes('\\n')" class="error-details">{{ error }}</pre>
                <span v-else>{{ error }}</span>
            </div>

            <!-- Top Actions for Inline Mode -->
            <div v-if="inline" class="top-actions">
                <div class="top-buttons">
                    <button @click="saveConfiguration" class="save-button top" :disabled="isSaving || isLoadingSiteBindings">
                        <span v-if="isSaving">Saving...</span>
                        <span v-else>Save Configuration</span>
                    </button>
                    <button v-if="hasUnsavedChanges" @click="resetChanges" class="reset-button top" :disabled="isSaving || isLoadingSiteBindings">Reset Changes</button>
                    <!-- Unsaved changes indicator -->
                    <div v-if="hasUnsavedChanges" class="changes-indicator-top">You have unsaved changes</div>
                </div>
            </div>

            <div :inert="isSaving">
                <!-- Network Bindings Section -->
                <div class="config-section">
                    <div class="section-header" @click="toggleSection('bindings')">
                        <span class="section-icon" :class="{ expanded: expandedSections.bindings }">▶</span>
                        <span class="section-title-icon">🔌</span>
                        <h3>Network Bindings</h3>
                        <button @click.stop="addBinding" class="add-button">+ Add Binding</button>
                    </div>

                    <div v-if="expandedSections.bindings" class="section-content">
                        <div v-if="bindings.length === 0" class="empty-state-section">
                            <div class="empty-icon">�</div>
                            <p>No network bindings configured</p>
                            <button @click="addBinding" class="add-button">+ Add First Binding</button>
                        </div>

                        <!-- Bindings List -->
                        <div v-for="(binding, bindingIndex) in bindings" :key="binding.id" class="server-item">
                            <div class="item-header compact" @click="toggleBinding(bindingIndex)">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isBindingExpanded(bindingIndex) }">▶</span>
                                    <span class="hierarchy-indicator binding-indicator">🔌</span>
                                    <h4>{{ binding.ip }}:{{ binding.port }}</h4>
                                    <span v-if="binding.is_admin" class="admin-badge">ADMIN</span>
                                    <span v-if="binding.is_tls" class="tls-badge">TLS</span>
                                </div>
                                <button @click.stop="removeBinding(bindingIndex)" class="remove-button compact" :disabled="bindings.length === 1">Remove</button>
                            </div>

                            <!-- Binding Content -->
                            <div v-if="isBindingExpanded(bindingIndex)" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field checkbox-grid">
                                        <label>
                                            <input v-model="binding.is_tls" type="checkbox" />
                                            Enable TLS (https://)
                                            <span class="help-icon" data-tooltip="Enable this if you want to secure the connection using TLS. If you do, you should also specify the paths to the TLS certificate and key files on the sites attached. If no certificates are referenced, Gruxi will generate self-signed certificates.">?</span>
                                        </label>
                                    </div>
                                </div>

                                <div class="form-grid max500 compact">
                                    <div class="compact half-width">
                                        <div class="form-field small-field">
                                            <label>IP Address</label>
                                            <input v-model="binding.ip" type="text" />
                                        </div>
                                    </div>
                                    <div class="compact half-width">
                                        <div class="form-field small-field">
                                            <label>Port</label>
                                            <input v-model.number="binding.port" type="number" min="1" max="65535" />
                                        </div>
                                    </div>
                                    <div class="compact half-width">
                                        <div class="form-field small-field">
                                            <label>Max Connections</label>
                                            <input v-model.number="binding.max_connections" type="number" min="1" max="4294967295" step="1" />
                                        </div>
                                    </div>
                                </div>
                            </div>
                        </div>
                    </div>
                </div>

                <!-- Sites Section -->
                <div class="config-section">
                    <div class="section-header" @click="toggleSection('sites')">
                        <span class="section-icon" :class="{ expanded: expandedSections.sites }">▶</span>
                        <span class="section-title-icon">🌐</span>
                        <h3>Sites</h3>
                        <button @click.stop="addSite" class="add-button">+ Add Site</button>
                    </div>

                    <div v-if="expandedSections.sites" class="section-content">
                        <div v-if="!config.sites || config.sites.length === 0" class="empty-state-section">
                            <div class="empty-icon">🌐</div>
                            <p>No sites configured</p>
                            <button @click="addSite" class="add-button">+ Add First Site</button>
                        </div>

                        <!-- Sites List -->
                        <div v-for="(site, siteIndex) in config.sites" :key="site.id" class="server-item">
                            <div class="item-header compact" @click="toggleSite(site.id)">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isSiteExpanded(site.id) }">▶</span>
                                    <span class="hierarchy-indicator site-indicator">🌐</span>
                                    <h4 class="site-hostname-title">{{ site.hostnames.join(' - ') || 'No hostnames' }}</h4>
                                    <span v-if="site.is_default" class="default-badge">DEFAULT</span>
                                    <span v-if="!site.is_enabled" class="admin-badge">DISABLED</span>
                                </div>
                                <button @click.stop="removeSite(site.id)" class="remove-button compact" :disabled="config.sites.length === 1">Remove</button>
                            </div>

                            <!-- Site Content -->
                            <div v-if="isSiteExpanded(site.id)" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field checkbox-grid compact">
                                        <label>
                                            <input v-model="site.is_enabled" type="checkbox" />
                                            Enabled
                                            <span class="help-icon" data-tooltip="If enabled, this site will be active and accessible.">?</span>
                                        </label>
                                        <label>
                                            <input v-model="site.is_default" type="checkbox" />
                                            Default Site
                                            <span class="help-icon" data-tooltip="If enabled, this site will be the default site for requests that do not match any other site.">?</span>
                                        </label>
                                    </div>
                                </div>

                                <!-- Associated Network Bindings -->
                                <div v-if="siteBindingStates[site.id]?.loading" class="form-grid compact">Loading site bindings...</div>
                                <div v-else-if="siteBindingStates[site.id]?.error" class="form-error-message">
                                    {{ siteBindingStates[site.id].error }}
                                    <button @click="loadSiteBindings(site.id)" class="retry-button">Retry</button>
                                </div>
                                <div v-else-if="siteBindingStates[site.id]?.loaded" class="form-grid compact">
                                    <div class="form-field checkbox-grid compact">
                                        <span>Listen on:</span>
                                        <label v-for="binding in getAvailableBindings()" :key="binding.id">
                                            <input type="checkbox" :checked="getSiteBindings(site.id).includes(binding.id)" @change="(e) => (e.target.checked ? associateSiteWithBinding(site.id, binding.id) : disassociateSiteFromBinding(site.id, binding.id))" />
                                            {{ binding.label }}
                                        </label>
                                    </div>
                                </div>

                                <div v-if="siteBindingStates[site.id]?.loaded && getSiteBindings(site.id).length === 0" class="form-grid compact">
                                    <div class="form-field">
                                        <div class="empty-association-warning-inline">⚠️ This site is not associated with any bindings and will not be accessible.</div>
                                    </div>
                                </div>

                                <!-- Request Processing Section -->
                                <div class="request-processing-section">
                                    <div class="subsection-header compact" @click="toggleSiteSubsection(siteIndex, 'requestProcessing')">
                                        <div class="header-left">
                                            <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(siteIndex, 'requestProcessing') }">▶</span>
                                            <h5 class="subsection-title">Hostnames</h5>
                                        </div>
                                    </div>

                                    <div v-if="isSiteSubsectionExpanded(siteIndex, 'requestProcessing')" class="section-top-margin">
                                        <div class="form-grid compact">
                                            <!-- Hostnames -->
                                            <div class="form-field">
                                                <label>
                                                    Hostnames (use * to match all hostnames)
                                                    <span class="help-icon" data-tooltip="Select all the hostnames that the site should respond to. Use * to match all hostnames.">?</span>
                                                </label>
                                                <TagInput v-model="site.hostnames" placeholder="Add hostname and press Enter..." />
                                            </div>

                                            <!-- Canonical Hostname -->
                                            <div class="form-field">
                                                <label>
                                                    Canonical Hostname
                                                    <span class="help-icon" data-tooltip="Optionally specify a canonical hostname for this site. If set, requests that come in with a different hostname will be redirected to the canonical hostname.">?</span>
                                                </label>
                                                <input v-model="site.canonical_host" type="text" placeholder="e.g. www.example.com" class="max500" />
                                            </div>

                                        </div>
                                    </div>
                                </div>

                                <!-- Processors Section -->
                                <div class="processors-section">
                                    <div class="subsection-header compact" @click="toggleSiteSubsection(siteIndex, 'processors')">
                                        <div class="header-left">
                                            <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(siteIndex, 'processors') }">▶</span>
                                            <h5 class="subsection-title">Processors ({{ getSiteProcessors(siteIndex).length }})</h5>
                                        </div>
                                        <div class="processors-toolbar">
                                            <button @click.stop="addProcessorToSite(siteIndex, 'static')" class="add-button small">+ Static Files</button>
                                            <button @click.stop="addProcessorToSite(siteIndex, 'php')" class="add-button small">+ PHP</button>
                                            <button @click.stop="addProcessorToSite(siteIndex, 'proxy')" class="add-button small">+ Proxy</button>
                                        </div>
                                    </div>

                                    <div v-if="isSiteSubsectionExpanded(siteIndex, 'processors')">
                                        <div v-if="getSiteProcessors(siteIndex).length === 0" class="empty-state-section small">
                                            <div class="empty-icon">⚙️</div>
                                            <p>No processors configured. This site will be unreachable.</p>
                                        </div>

                                        <!-- Processors List -->
                                        <div v-for="(processor, processorIndex) in getSiteProcessorModels(siteIndex)" :key="processor.handler.id" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteProcessor(siteIndex, processorIndex)">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteProcessorExpanded(siteIndex, processorIndex) }">▶</span>
                                                    <span v-if="processor.handler.processor.type === 'static'" class="hierarchy-indicator">📄</span>
                                                    <span v-else-if="processor.handler.processor.type === 'php'" class="hierarchy-indicator">🐘</span>
                                                    <span v-else-if="processor.handler.processor.type === 'proxy'" class="hierarchy-indicator">🔀</span>
                                                    <h6>{{ processor.handler.name || processor.handler.processor.type?.toUpperCase() + ' Processor' }}</h6>
                                                    <span class="priority-badge">Priority: {{ processorIndex + 1 }}</span>
                                                    <div class="priority-controls">
                                                        <button @click.stop="moveProcessorOrder(siteIndex, processor.handler.id, 'up')" class="priority-adjust-button" title="Move up">▲</button>
                                                        <button @click.stop="moveProcessorOrder(siteIndex, processor.handler.id, 'down')" class="priority-adjust-button" title="Move down">▼</button>
                                                    </div>
                                                    <span v-if="!processor.handler.is_enabled" class="admin-badge">DISABLED</span>
                                                </div>
                                                <button @click.stop="removeProcessorFromSite(siteIndex, processorIndex)" class="remove-button compact small">Remove</button>
                                            </div>

                                            <!-- Processor Content -->
                                            <div v-if="isSiteProcessorExpanded(siteIndex, processorIndex)" class="item-content">
                                                <div class="processor-config">
                                                    <div class="form-grid compact">
                                                        <div class="form-field checkbox-grid compact">
                                                            <label>
                                                                <input v-model="processor.handler.is_enabled" type="checkbox" />
                                                                Enabled
                                                            </label>

                                                            <label v-if="processor.handler.processor.type === 'proxy'">
                                                                <input v-model="processor.proxy_config.verify_tls_certificates" type="checkbox" />
                                                                Verify TLS Certificates
                                                                <span class="help-icon" data-tooltip="If enabled, TLS certificates of the upstream server will be verified when proxying. For self-signed certificates, this should likely be disabled.">?</span>
                                                            </label>
                                                        </div>
                                                    </div>

                                                    <div class="form-grid compact">
                                                        <div class="form-field">
                                                            <label>Name <span class="help-icon" data-tooltip="The name of the processor, used for identification purposes only.">?</span></label>
                                                            <input v-model="processor.handler.name" type="text" placeholder="Processor name" />
                                                        </div>

                                                        <div class="form-field">
                                                            <label>URL Match Patterns <span class="help-icon" data-tooltip="'*' alone is used to match on all urls and means that this processor will try to serve all urls, if possible. You can add multiple patterns to match for this processor, such as '/assets/*' and '/static*'. If no * is present in start or end for a pattern, the pattern will match exactly.">?</span></label>
                                                            <TagInput v-model="processor.handler.url_match" placeholder="Enter pattern and press Enter" />
                                                        </div>

                                                        <!-- Processor type-specific configuration -->
                                                        <div v-if="processor.handler.processor.type === 'static'" class="form-field">
                                                            <div v-if="processor.static_config" class="processor-type-config form-grid">
                                                                <label>
                                                                    Web Root
                                                                    <span class="help-icon" data-tooltip="Directory to serve static files from, relative (./www-default) or absolute.">?</span>
                                                                </label>
                                                                <input v-model="processor.static_config.web_root" type="text" placeholder="./www-default" />

                                                                <div class="list-field compact">
                                                                    <label>Index Files <span class="help-icon" data-tooltip="If a users requests a directory, Gruxi looks after these files to be served, such as 'index.html'.">?</span></label>
                                                                    <div class="list-items">
                                                                        <div v-for="(file, fileIndex) in processor.static_config.web_root_index_file_list" :key="fileIndex" class="list-item">
                                                                            <input v-model="processor.static_config.web_root_index_file_list[fileIndex]" type="text" placeholder="index.html" />
                                                                            <button @click="processor.static_config.web_root_index_file_list.splice(fileIndex, 1)" class="remove-item-button">×</button>
                                                                        </div>
                                                                        <button @click="processor.static_config.web_root_index_file_list.push('index.html')" class="add-item-button">+ Add Index File</button>
                                                                    </div>
                                                                </div>
                                                            </div>

                                                            <div v-else class="empty-association-warning-inline">⚠️ Static processor config not found</div>
                                                        </div>

                                                        <div v-else-if="processor.handler.processor.type === 'php'" class="form-field">
                                                            <div v-if="processor.php_config" class="processor-type-config">
                                                                <label>Served By <span class="help-icon" data-tooltip="Select the PHP handler type used to serve PHP files. The Windows PHP-CGI option is mostly on Windows platforms and refers to a managed instance of PHP-CGI controlled by Gruxi. On Linux systems, PHP-FPM (FastCGI Process Manager) should be used.">?</span></label>
                                                                <select v-model="processor.php_config.served_by_type">
                                                                    <option value="php-fpm">PHP-FPM (FastCGI)</option>
                                                                    <option value="win-php-cgi">Windows PHP-CGI (managed)</option>
                                                                </select>

                                                                <div class="two-column-layout">
                                                                    <div class="half-width">
                                                                        <label>
                                                                            Local Web Root
                                                                            <span class="help-icon" data-tooltip="Local web root Gruxi uses to resolve PHP files (Used by the local managed PHP-CGI mode as the web root).">?</span>
                                                                        </label>
                                                                        <input v-model="processor.php_config.local_web_root" type="text" placeholder="./www-default" />
                                                                    </div>
                                                                    <div class="half-width">
                                                                        <label>Request Timeout (seconds) <span class="help-icon" data-tooltip="Request timeout in seconds for PHP requests. This supersedes the request timeout defined in php.ini file and this should be set equal or a bit higher than the max_execution_time setting in php.ini.">?</span></label>
                                                                        <input v-model.number="processor.php_config.request_timeout" type="number" min="1" max="3600" />
                                                                    </div>
                                                                </div>

                                                                <div v-if="processor.php_config.served_by_type === 'php-fpm'" class="two-column-layout">
                                                                    <div class="half-width">
                                                                        <label>FastCGI IP:Port <span class="help-icon" data-tooltip="IP address and port of the FastCGI server, if using the PHP-FPM mode (e.g., 127.0.0.1:9000)">?</span></label>
                                                                        <input v-model="processor.php_config.fastcgi_ip_and_port" type="text" placeholder="127.0.0.1:9000" />
                                                                    </div>
                                                                    <div class="half-width">
                                                                        <label>FastCGI Web Root <span class="help-icon" data-tooltip="Web root directory used by the FastCGI server, if using the PHP-FPM mode (e.g., /var/www/html). File request paths will be rewritten to match this root.">?</span></label>
                                                                        <input v-model="processor.php_config.fastcgi_web_root" type="text" placeholder="/var/www/html" />
                                                                    </div>
                                                                </div>

                                                                <div v-else-if="processor.php_config.served_by_type === 'win-php-cgi'" class="form-field">
                                                                    <label>PHP-CGI Handler <span class="help-icon" data-tooltip="Select the PHP-CGI handler to use for processing PHP requests in the Windows PHP-CGI mode.">?</span></label>
                                                                    <select v-if="config.php_cgi_handlers && config.php_cgi_handlers.length" v-model="processor.php_config.php_cgi_handler_id">
                                                                        <option value="">-- Select Handler --</option>
                                                                        <option v-for="h in config.php_cgi_handlers" :key="h.id" :value="h.id">{{ (h.name && String(h.name).trim().length ? h.name : 'PHP-CGI') + ' (' + h.id + ')' }}</option>
                                                                    </select>
                                                                    <input v-else v-model="processor.php_config.php_cgi_handler_id" type="text" placeholder="PHP-CGI handler UUID" />
                                                                </div>

                                                                <div class="form-field">
                                                                    <label>Server software FastCGI spoof <span class="help-icon" data-tooltip="Gruxi will send 'Gruxi' as the server software string in the FastCGI headers to PHP interpreter. Some systems may check this string for compatibility or security reasons. For WordPress, setting this to 'nginx' can help avoid issues with permalinks.">?</span></label>
                                                                    <input v-model="processor.php_config.server_software_spoof" type="text" placeholder="For WordPress, set this to: nginx" />
                                                                </div>
                                                            </div>
                                                            <div v-else class="empty-association-warning-inline">⚠️ PHP processor config not found</div>
                                                        </div>

                                                        <div v-else-if="processor.handler.processor.type === 'proxy'" class="form-field">
                                                            <div v-if="processor.proxy_config" class="processor-type-config">
                                                                <div class="two-column-layout">
                                                                    <div class="half-width">
                                                                        <label>Proxy Type <span class="help-icon" data-tooltip="Select the type of proxy to use for this processor. Currently only HTTP is supported.">?</span></label>
                                                                        <select v-model="processor.proxy_config.proxy_type">
                                                                            <option value="http">HTTP</option>
                                                                        </select>
                                                                    </div>
                                                                    <div class="half-width">
                                                                        <label>Load Balancing Strategy <span class="help-icon" data-tooltip="Select the strategy used to distribute requests among upstream servers. Currently only Round Robin is supported.">?</span></label>
                                                                        <select v-model="processor.proxy_config.load_balancing_strategy">
                                                                            <option value="round_robin">Round Robin</option>
                                                                        </select>
                                                                    </div>
                                                                </div>

                                                                <div class="form-field">
                                                                    <label>Upstream Servers <span class="help-icon" data-tooltip="List of upstream servers to which requests will be proxied, in the form: 'http://hostname:port' or 'https://hostname:port'.">?</span></label>
                                                                    <div class="list-items">
                                                                        <div v-for="(server, serverIndex) in processor.proxy_config.upstream_servers" :key="serverIndex" class="list-item">
                                                                            <input v-model="processor.proxy_config.upstream_servers[serverIndex]" type="text" placeholder="http://localhost:8080" />
                                                                            <button @click="processor.proxy_config.upstream_servers.splice(serverIndex, 1)" class="remove-item-button">×</button>
                                                                        </div>
                                                                        <button @click="processor.proxy_config.upstream_servers.push('http://localhost:8080')" class="add-item-button">+ Add Upstream</button>
                                                                    </div>
                                                                </div>

                                                                <div class="two-column-layout">
                                                                    <div class="half-width">
                                                                        <label>Timeout (seconds) <span class="help-icon" data-tooltip="Timeout, in seconds, for proxy requests to upstream server before connection is considered failed.">?</span></label>
                                                                        <input v-model.number="processor.proxy_config.timeout_seconds" type="number" min="1" max="3600" />
                                                                    </div>
                                                                    <div class="half-width"></div>
                                                                </div>

                                                                <div class="two-column-layout">
                                                                    <div class="half-width">
                                                                        <label>
                                                                            Health Check Path (empty = disabled)
                                                                            <span class="help-icon" data-tooltip="Path to check on upstream server for health status. Only checks for HTTP 200 OK response and content is ignored. Example: '/health' or '/' or '/health?key=123'. To disable, leave the field empty.">?</span>
                                                                        </label>
                                                                        <input v-model="processor.proxy_config.health_check_path" type="text" placeholder="/health" />
                                                                    </div>
                                                                    <div class="half-width">
                                                                        <label>Health Check Interval (seconds) <span class="help-icon" data-tooltip="Interval, in seconds, between health checks to upstream server.">?</span></label>
                                                                        <input v-model.number="processor.proxy_config.health_check_interval_seconds" type="number" min="1" max="86400" />
                                                                    </div>
                                                                </div>
                                                                <div class="two-column-layout">
                                                                    <div class="half-width">
                                                                        <label>Health Check Timeout (seconds) <span class="help-icon" data-tooltip="Timeout, in seconds, for each health check request to upstream server. Should be kept relatively low, like 5 seconds.">?</span></label>
                                                                        <input v-model.number="processor.proxy_config.health_check_timeout_seconds" type="number" min="1" max="3600" />
                                                                    </div>
                                                                    <div class="half-width"></div>
                                                                </div>

                                                                <div class="list-field compact">
                                                                    <label>URL Rewrites <span class="help-icon" data-tooltip="Define rules to rewrite URLs before they are sent to the upstream server, which is done as a search/replace in the full url, considering whether it should be case sensitive or not.">?</span></label>
                                                                    <div class="list-items">
                                                                        <div v-for="(rw, rwIndex) in processor.proxy_config.url_rewrites" :key="rwIndex" class="list-item url-rewrite-item">
                                                                            <div class="rewrite-row">
                                                                                <div class="rewrite-field">
                                                                                    <label class="rewrite-label">From:</label>
                                                                                    <input v-model="rw.from" type="text" placeholder="/path" class="key-input" />
                                                                                </div>
                                                                                <div class="rewrite-field">
                                                                                    <label class="rewrite-label">To:</label>
                                                                                    <input v-model="rw.to" type="text" placeholder="/new-path" class="value-input" />
                                                                                </div>
                                                                                <button @click="processor.proxy_config.url_rewrites.splice(rwIndex, 1)" class="remove-item-button rewrite-remove-button">×</button>
                                                                            </div>
                                                                            <label class="inline-checkbox">
                                                                                <input v-model="rw.is_case_insensitive" type="checkbox" />
                                                                                Is case insensitive? <span class="help-icon" data-tooltip="If enabled, the URL rewrite rule will be applied in a case-insensitive manner. Eg. if enabled, the rewrite '/API' to '/my-site-api' will also be applied to '/api', '/Api' and changed to '/my-site-api'. If not enabled, only the exact case will be matched.">?</span>
                                                                            </label>
                                                                        </div>
                                                                        <button @click="processor.proxy_config.url_rewrites.push({ from: '', to: '', is_case_insensitive: false })" class="add-item-button">+ Add Rewrite</button>
                                                                    </div>
                                                                </div>

                                                                <div class="form-grid compact">
                                                                    <div class="form-field checkbox-grid compact">
                                                                        <label>
                                                                            <input v-model="processor.proxy_config.preserve_host_header" type="checkbox" />
                                                                            Preserve Host Header
                                                                            <span class="help-icon" data-tooltip="If enabled, the original Host header from the client request will be preserved when proxying to the upstream server.">?</span>
                                                                        </label>
                                                                    </div>
                                                                    <div class="form-field">
                                                                        <label>Forced Host Header (optional) <span class="help-icon" data-tooltip="If set, this value will be used as the Host header when proxying to the upstream server, overriding the original Host header from the client request. Will break HTTP2 requests and should probably in most cases not be used.">?</span></label>
                                                                        <input v-model="processor.proxy_config.forced_host_header" type="text" placeholder="example.com" />
                                                                    </div>
                                                                </div>
                                                            </div>
                                                            <div v-else class="empty-association-warning-inline">⚠️ Proxy processor config not found</div>
                                                        </div>
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                    </div>
                                </div>

                                <!-- TLS Settings -->
                                <div class="tls-settings-section">
                                    <div class="subsection-header compact" @click="toggleSiteSubsection(siteIndex, 'tls')">
                                        <div class="header-left">
                                            <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(siteIndex, 'tls') }">▶</span>
                                            <h5 class="subsection-title">TLS Settings</h5>
                                        </div>
                                    </div>

                                    <div v-if="isSiteSubsectionExpanded(siteIndex, 'tls')">
                                        <div class="form-grid compact">
                                            <div class="form-field checkbox-grid compact">
                                                <label>
                                                    <input v-model="site.tls_automatic_enabled" type="checkbox" />
                                                    Enable Automatic TLS Certificates
                                                    <span class="help-icon" data-tooltip="If enabled, Gruxi will automatically obtain and renew TLS certificates for this site. Requires listening on port 443 and hostnames must be publicly reachable.">?</span>
                                                </label>

                                                <label>
                                                    <input v-model="site.force_tls" type="checkbox" />
                                                    Force TLS
                                                    <span class="help-icon" data-tooltip="If enabled, all HTTP requests will be redirected to TLS on the selected port.">?</span>
                                                </label>
                                            </div>
                                        </div>

                                        <div class="form-grid compact" v-if="site.force_tls">
                                            <div class="form-field compact">
                                                <label>
                                                    Force TLS Port
                                                    <span class="help-icon" data-tooltip="Select which port to redirect HTTP requests to TLS. By default, this will be 443. If not, specify the desired port. The port needs to be one of the ports the site is listening on.">?</span>
                                                </label>
                                                <input v-model="site.force_tls_port" type="number" min="1" max="65535" />
                                            </div>
                                        </div>

                                        <div class="tls-grid-full" v-if="!site.tls_automatic_enabled">
                                            <div class="tls-paths-row">
                                                <div class="form-field">
                                                    <label
                                                        >Certificate File Path
                                                        <span class="help-icon" data-tooltip="TLS certificate file. You can specify an absolute path or a filename inside the certificates directory Such as 'mycert.pem' or '/etc/ssl/certs/mycert.pem'.">?</span>
                                                        <span class="admin-badge">BASE PATH: {{ appPaths.certificates_dir }}</span>
                                                    </label>
                                                    <input v-model="site.tls_cert_path" type="text" placeholder="Path to certificate file" :disabled="site.tls_automatic_enabled" />
                                                </div>
                                                <div class="form-field">
                                                    <label
                                                        >Private Key File Path
                                                        <span class="help-icon" data-tooltip="TLS private key file. You can specify an absolute path or a filename inside the certificates directory Such as 'mykey.pem' or '/etc/ssl/private/mykey.pem'.">?</span>
                                                        <span class="admin-badge">BASE PATH: {{ appPaths.certificates_dir }}</span>
                                                    </label>
                                                    <input v-model="site.tls_key_path" type="text" placeholder="Path to private key file" :disabled="site.tls_automatic_enabled" />
                                                </div>
                                            </div>
                                            <div class="tls-content-row">
                                                <div class="form-field">
                                                    <label>Certificate Content (PEM format)</label>
                                                    <textarea v-model="site.tls_cert_content" placeholder="Paste your certificate content here in PEM format (-----BEGIN CERTIFICATE-----...)" rows="6" class="tls-content-textarea"></textarea>
                                                </div>
                                                <div class="form-field">
                                                    <label>Private Key Content (PEM format)</label>
                                                    <textarea v-model="site.tls_key_content" placeholder="Paste your private key content here in PEM format (-----BEGIN PRIVATE KEY-----...)" rows="6" class="tls-content-textarea"></textarea>
                                                </div>
                                            </div>
                                        </div>
                                    </div>
                                </div>

                                <div class="features-section">
                                    <div class="subsection-header compact" @click="toggleSiteSubsection(site.id, 'features')">
                                        <div class="header-left">
                                            <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'features') }">▶</span>
                                            <h5 class="subsection-title">Features</h5>
                                        </div>
                                        <div class="processors-toolbar features-toolbar">
                                            <span v-if="site.access_log_config" class="feature-badge"><span aria-hidden="true">📝</span> Access Log <span class="visually-hidden">enabled</span></span>
                                            <span v-if="site.file_cache_config" class="feature-badge"><span aria-hidden="true">📁</span> File Cache <span class="visually-hidden">enabled</span></span>
                                            <span v-if="site.http_caching_config" class="feature-badge"><span aria-hidden="true">🌐</span> HTTP Caching <span class="visually-hidden">enabled</span></span>
                                            <span v-if="site.rate_limit_config" class="feature-badge"><span aria-hidden="true">🚦</span> Rate Limiting <span class="visually-hidden">enabled</span></span>
                                            <span v-if="site.short_caches_config" class="feature-badge"><span aria-hidden="true">⏱️</span> Short Caches <span class="visually-hidden">enabled</span></span>
                                            <span v-if="site.rewrite_config" class="feature-badge"><span aria-hidden="true">🔀</span> Rewrite <span class="visually-hidden">enabled</span></span>
                                            <span v-if="site.header_config" class="feature-badge"><span aria-hidden="true">🏷️</span> Headers <span class="visually-hidden">enabled</span></span>
                                            <button v-if="!site.access_log_config" @click.stop="addSiteAccessLog(site)" class="add-button small">+ Access Log</button>
                                            <button v-if="!site.file_cache_config" @click.stop="addSiteFileCache(site)" class="add-button small">+ File Cache</button>
                                            <button v-if="!site.http_caching_config" @click.stop="addSiteHttpCaching(site)" class="add-button small">+ HTTP Caching</button>
                                            <button v-if="!site.rate_limit_config" @click.stop="addSiteRateLimit(site)" class="add-button small">+ Rate Limiting</button>
                                            <button v-if="!site.short_caches_config" @click.stop="addSiteShortCaches(site)" class="add-button small">+ Short Caches</button>
                                            <button v-if="!site.rewrite_config" @click.stop="addSiteRewrite(site)" class="add-button small">+ Rewrite</button>
                                            <button v-if="!site.header_config" @click.stop="addSiteHeaders(site)" class="add-button small">+ Headers</button>
                                        </div>
                                    </div>

                                    <div v-if="isSiteSubsectionExpanded(site.id, 'features')">
                                        <div v-if="site.rewrite_config" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteSubsection(site.id, 'rewrite')">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'rewrite') }">▶</span>
                                                    <span class="hierarchy-indicator" aria-hidden="true">🔀</span>
                                                    <h6>Rewrite</h6>
                                                    <span class="default-badge">ENABLED</span>
                                                </div>
                                                <button @click.stop="site.rewrite_config = null" class="remove-button compact small">Remove</button>
                                            </div>
                                            <div v-if="isSiteSubsectionExpanded(site.id, 'rewrite')" class="item-content">
                                                <div class="form-field feature-list">
                                                    <label>Rewrite Requests
                                                        <span class="help-icon" data-tooltip="Choose how to rewrite requests. See documentation for more details.">?</span>
                                                    </label>
                                                    <div class="doc-link">
                                                        <a href="https://gruxi.org/docs/configuration/sites/rewrites/" target="_blank">Documentation on rewrite requests</a>
                                                    </div>
                                                    <label>
                                                        <input v-model="site.rewrite_config.rewrite_functions" type="checkbox" value="OnlyWebRootIndexForSubdirs" />
                                                        Rewrite requests to the index file in the web root
                                                    </label>
                                                    <small>Checks whether the request targets an existing file. If it does, Gruxi serves the file. Otherwise, it rewrites the request to the index file in the web root. Required for many CMS, like WordPress, Laravel, and others.</small>
                                                </div>
                                            </div>
                                        </div>
                                        <div v-if="site.header_config" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteSubsection(site.id, 'headers')">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'headers') }">▶</span>
                                                    <span class="hierarchy-indicator" aria-hidden="true">🏷️</span>
                                                    <h6>Headers</h6>
                                                    <span class="default-badge">ENABLED</span>
                                                </div>
                                                <button @click.stop="site.header_config = null" class="remove-button compact small">Remove</button>
                                            </div>
                                            <div v-if="isSiteSubsectionExpanded(site.id, 'headers')" class="item-content">
                                                <div class="form-field feature-list">
                                                    <label>Add extra HTTP headers to responses</label>
                                                    <div class="list-items">
                                                        <div v-for="(hdr, hdrIndex) in site.header_config.extra_headers" :key="hdrIndex" class="list-item key-value">
                                                            <input v-model="hdr.key" type="text" placeholder="Header Key" class="key-input" />
                                                            <input v-model="hdr.value" type="text" placeholder="Header Value" class="value-input" />
                                                            <button @click="removeExtraHeader(site, hdrIndex)" class="remove-item-button">×</button>
                                                        </div>
                                                        <button @click="addExtraHeader(site)" class="add-item-button">+ Add Header</button>
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                        <div v-if="site.access_log_config" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteSubsection(site.id, 'access-log')">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'access-log') }">▶</span>
                                                    <span class="hierarchy-indicator" aria-hidden="true">📝</span>
                                                    <h6>Access Log</h6>
                                                    <span class="default-badge">ENABLED</span>
                                                </div>
                                                <button @click.stop="site.access_log_config = null" class="remove-button compact small">Remove</button>
                                            </div>
                                            <div v-if="isSiteSubsectionExpanded(site.id, 'access-log')" class="item-content">
                                                <div class="form-grid compact">
                                                    <div class="form-field">
                                                        <label>
                                                            Access Log File
                                                            <span class="help-icon" data-tooltip="Log file name relative to the default log location, or a full absolute path.">?</span>
                                                            <span class="admin-badge">BASE PATH: {{ appPaths.logs_dir }}</span>
                                                        </label>
                                                        <input v-model="site.access_log_config.file_path" type="text" placeholder="Path to log file" />
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                        <div v-if="site.file_cache_config" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteSubsection(site.id, 'file-cache')">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'file-cache') }">▶</span>
                                                    <span class="hierarchy-indicator" aria-hidden="true">📁</span>
                                                    <h6>File Cache</h6>
                                                    <span class="default-badge">ENABLED</span>
                                                </div>
                                                <button @click.stop="site.file_cache_config = null" class="remove-button compact small">Remove</button>
                                            </div>
                                            <div v-if="isSiteSubsectionExpanded(site.id, 'file-cache')" class="item-content">
                                                <div class="form-grid compact">
                                                    <div class="form-grid">
                                                        <div class="form-field">
                                                            <label>Max Cached Files/Directories <span class="help-icon" data-tooltip="Target number of files and directories to cache for this site.">?</span></label>
                                                            <input v-model.number="site.file_cache_config.cache_item_size" type="number" min="1" />
                                                        </div>
                                                        <div class="form-field">
                                                            <label>Max Size Per File (MB) <span class="help-icon" data-tooltip="Files larger than this size are not cached.">?</span></label>
                                                            <input :value="site.file_cache_config.cache_max_size_per_file / (1024 * 1024)" @change="site.file_cache_config.cache_max_size_per_file = $event.target.value === '' ? '' : mbToBytes(Number($event.target.value))" type="number" min="0.00000095367431640625" step="any" />
                                                        </div>
                                                        <div class="form-field">
                                                            <label>Max Time To Keep a File Cached (seconds) <span class="help-icon" data-tooltip="Longer durations can delay the visibility of file changes.">?</span></label>
                                                            <input v-model.number="site.file_cache_config.max_item_lifetime" type="number" min="1" />
                                                        </div>
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                        <div v-if="site.http_caching_config" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteSubsection(site.id, 'http-caching')">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'http-caching') }">▶</span>
                                                    <span class="hierarchy-indicator" aria-hidden="true">🌐</span>
                                                    <h6>HTTP Caching</h6>
                                                    <span class="default-badge">ENABLED</span>
                                                </div>
                                                <button @click.stop="site.http_caching_config = null" class="remove-button compact small">Remove</button>
                                            </div>
                                            <div v-if="isSiteSubsectionExpanded(site.id, 'http-caching')" class="item-content">
                                                <div class="form-grid compact">
                                                    <div class="form-grid">
                                                        <p>Enables ETag, Last-Modified, Expires and Cache-Control headers for static files.</p>
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                        <div v-if="site.rate_limit_config" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteSubsection(site.id, 'rate-limit')">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'rate-limit') }">▶</span>
                                                    <span class="hierarchy-indicator" aria-hidden="true">🚦</span>
                                                    <h6>Rate Limiting</h6>
                                                    <span class="default-badge">ENABLED</span>
                                                </div>
                                                <button @click.stop="site.rate_limit_config = null" class="remove-button compact small">Remove</button>
                                            </div>
                                            <div v-if="isSiteSubsectionExpanded(site.id, 'rate-limit')" class="item-content">
                                                <div class="form-grid compact">
                                                    <div class="form-grid">
                                                        <p>Rate limiting helps control the average request rate to prevent abuse.</p>
                                                        <p>Make sure to only enable per-IP rate limiting on edge servers, otherwise all requests will be limited by the per-IP rate limit.</p>
                                                        <div class="form-field">
                                                            <label>Site Limit (requests per second) <span class="help-icon" data-tooltip="Maximum average request rate across the site. 0 means no limit.">?</span></label>
                                                            <input v-model.number="site.rate_limit_config.site_rate_limit" type="number" min="0" max="4294967295" step="1" />
                                                        </div>
                                                        <div class="form-field">
                                                            <label>Per-IP Limit (requests per second) <span class="help-icon" data-tooltip="Maximum average request rate per IP address. 0 means no limit.">?</span></label>
                                                            <input v-model.number="site.rate_limit_config.ip_rate_limit" type="number" min="0" max="4294967295" step="1" />
                                                        </div>
                                                        <p>Set either limit to 0 for no limit.</p>
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                        <div v-if="site.short_caches_config" class="processor-item">
                                            <div class="item-header compact" @click="toggleSiteSubsection(site.id, 'short-caches')">
                                                <div class="header-left">
                                                    <span class="section-icon" :class="{ expanded: isSiteSubsectionExpanded(site.id, 'short-caches') }">▶</span>
                                                    <span class="hierarchy-indicator" aria-hidden="true">⏱️</span>
                                                    <h6>Short Caches</h6>
                                                    <span class="default-badge">ENABLED</span>
                                                </div>
                                                <button @click.stop="site.short_caches_config = null" class="remove-button compact small">Remove</button>
                                            </div>
                                            <div v-if="isSiteSubsectionExpanded(site.id, 'short-caches')" class="item-content">
                                                <div class="form-grid compact">
                                                    <div class="form-grid">
                                                        <p>Allows short-lived caches for frequently accessed files when the file cache is disabled, and for compressed responses.</p>
                                                    </div>
                                                </div>
                                            </div>
                                        </div>
                                    </div>
                                </div>
                            </div>
                        </div>
                    </div>
                </div>

                <!-- Managed External Systems Section -->
                <div class="config-section">
                    <div class="section-header" @click="toggleSection('managedExternalSystems')">
                        <span class="section-icon" :class="{ expanded: expandedSections.managedExternalSystems }">▶</span>
                        <span class="section-title-icon">🔌</span>
                        <h3>Managed External Systems</h3>
                        <button @click.stop="addPhpCgiHandler" class="add-button">+ Add System</button>
                    </div>

                    <div v-if="expandedSections.managedExternalSystems" class="section-content">
                        <div v-if="!config.php_cgi_handlers || config.php_cgi_handlers.length === 0" class="empty-state-section">
                            <div class="empty-icon">🔌</div>
                            <p>No managed external systems configured</p>
                            <button @click="addPhpCgiHandler" class="add-button">+ Add First System</button>
                        </div>

                        <!-- Managed External Systems List (PHP-CGI only for now) -->
                        <div v-for="(handler, handlerIndex) in config.php_cgi_handlers" :key="handler.id" class="server-item">
                            <div class="item-header compact" @click="togglePhpCgiHandler(handlerIndex)">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isPhpCgiHandlerExpanded(handlerIndex) }">▶</span>
                                    <span class="hierarchy-indicator handler-indicator">🔌</span>
                                    <h4>{{ handler.name || 'PHP-CGI' }}</h4>
                                    <span class="handler-type-badge">PHP-CGI</span>
                                    <span class="item-summary">{{ handler.id }}</span>
                                </div>
                                <button @click.stop="removePhpCgiHandler(handlerIndex)" class="remove-button compact">Remove</button>
                            </div>

                            <!-- Managed External System Content -->
                            <div v-if="isPhpCgiHandlerExpanded(handlerIndex)" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field">
                                        <label>Name</label>
                                        <input v-model="handler.name" type="text" placeholder="e.g., PHP-CGI Pool" />
                                    </div>
                                    <div class="form-field">
                                        <label>
                                            Executable Path
                                            <span class="help-icon" data-tooltip="Full path to php-cgi.exe. This must exist on the server running Gruxi.">?</span>
                                        </label>
                                        <input v-model="handler.executable" type="text" placeholder="C:/path/to/php-cgi.exe" />
                                    </div>
                                    <div class="form-field">
                                        <label>Concurrent Threads (0 = auto)</label>
                                        <input v-model.number="handler.concurrent_threads" type="number" min="0" max="1000" />
                                    </div>
                                </div>
                            </div>
                        </div>
                    </div>
                </div>

                <!-- Core Settings Section -->
                <div class="config-section">
                    <div class="section-header" @click="toggleSection('core')">
                        <span class="section-icon" :class="{ expanded: expandedSections.core }">▶</span>
                        <span class="section-title-icon">⚡</span>
                        <h3>Core Settings</h3>
                    </div>

                    <div v-if="expandedSections.core" class="section-content">
                        <!-- Base settings -->
                        <div class="binding-item">
                            <div class="item-header compact" @click="toggleCoreSubsection('baseSettings')">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isCoreSubsectionExpanded('baseSettings') }">▶</span>
                                    <span class="hierarchy-indicator">⚙️</span>
                                    <h4>Base Settings</h4>
                                </div>
                            </div>

                            <div v-if="isCoreSubsectionExpanded('baseSettings')" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field">
                                        <label>
                                            Global Max Connections
                                            <span class="help-icon" data-tooltip="Maximum concurrent client connections across all bindings.">?</span>
                                        </label>
                                        <input v-model.number="config.core.server_settings.max_connections" type="number" min="1" max="4294967295" step="1" />
                                    </div>
                                    <div class="form-field">
                                        <label>
                                            Max Body Size (MB)
                                            <span class="help-icon" data-tooltip="Maximum allowed HTTP request body size, in megabytes. This is applied server-wide.">?</span>
                                        </label>
                                        <input v-model.number="serverMaxBodySizeMb" type="number" min="0.01" step="0.01" />
                                    </div>
                                    <div class="form-field">
                                        <label>
                                            Global Request Body Buffer (MiB)
                                            <span class="help-icon" data-tooltip="Total memory Gruxi can use to buffer request bodies across all connections. Buffered uploads (such as chunked and PHP/FastCGI uploads) can receive HTTP 503 when this budget is full, even below the per-request size limit. Changes apply immediately. Existing buffers keep their space until released.">?</span>
                                        </label>
                                        <input v-model.number="globalRequestBodyBufferMiB" type="number" min="0.01" step="0.01" />
                                    </div>

                                    <div class="form-field full-width">
                                        <div class="compact">
                                            <label>
                                                Blocked File Patterns
                                                <span class="help-icon" data-tooltip="File extensions to block from being served by static file handlers (e.g. .php, .sql). Each value must start with a dot. When a client requests a blocked file they will see a HTTP 404 error, so it just seems like it is not found.">?</span>
                                            </label>
                                            <TagInput v-model="config.core.server_settings.blocked_file_patterns" placeholder="Add pattern and press Enter... (e.g. .bak)" />
                                        </div>
                                    </div>
                                    <div class="form-field full-width">
                                        <div class="compact">
                                            <label>
                                                Trusted Proxy IPs
                                                <span class="help-icon" data-tooltip="Exact IPv4 or IPv6 addresses. Gruxi preserves forwarding chains only from these socket peers. Add only proxies that sanitize forwarding headers from their clients.">?</span>
                                            </label>
                                            <TagInput v-model="config.core.server_settings.trusted_proxy_ips" placeholder="Add an IP address and press Enter (e.g. 192.0.2.10)" />
                                        </div>
                                    </div>
                                </div>
                            </div>
                        </div>

                        <!-- Admin portal Settings -->
                        <div class="binding-item">
                            <div class="item-header compact" @click="toggleCoreSubsection('adminPortal')">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isCoreSubsectionExpanded('adminPortal') }">▶</span>
                                    <span class="hierarchy-indicator">🛡️</span>
                                    <h4>Admin Portal</h4>
                                </div>
                            </div>

                            <div v-if="isCoreSubsectionExpanded('adminPortal')" class="item-content">
                                <div class="form-grid compact">
                                    <h5>General</h5>
                                    <div class="form-field">
                                        <label>Domain Name <span class="help-icon" data-tooltip="The domain name for the admin portal. Required when using automatic TLS. Example: admin.example.com">?</span></label>
                                        <input v-model="config.core.admin_portal.domain_name" type="text" placeholder="admin.example.com" />
                                    </div>

                                    <hr />

                                    <h5>TLS Settings for Admin Portal</h5>

                                    <div class="form-field full-width">
                                        <label>
                                            <input v-model="config.core.admin_portal.tls_automatic_enabled" type="checkbox" />
                                            Enable Automatic TLS (Let's Encrypt)
                                            <span class="help-icon" data-tooltip="When enabled, Gruxi will automatically obtain and renew TLS certificates from Let's Encrypt for the admin portal. Requires a valid public domain name and proper DNS configuration.">?</span>
                                        </label>
                                    </div>

                                    <div v-if="!config.core.admin_portal.tls_automatic_enabled" class="form-field">
                                        <label
                                            >TLS Certificate Path <span class="help-icon" data-tooltip="Absolute or relative path (relative to base path for certificates) to the TLS certificate file for the admin portal. Only used when automatic TLS is disabled.">?</span> <span class="admin-badge">Base Path: {{ appPaths.certificates_dir }}</span></label
                                        >
                                        <input v-model="config.core.admin_portal.tls_certificate_path" type="text" />
                                    </div>
                                    <div v-if="!config.core.admin_portal.tls_automatic_enabled" class="form-field">
                                        <label
                                            >TLS Key Path <span class="help-icon" data-tooltip="Absolute or relative path (relative to base path for certificates) to the TLS key file for the admin portal. Only used when automatic TLS is disabled.">?</span> <span class="admin-badge">Base Path: {{ appPaths.certificates_dir }}</span></label
                                        >
                                        <input v-model="config.core.admin_portal.tls_key_path" type="text" />
                                    </div>

                                    <hr />

                                    <h5>Unauthenticated Access to Admin Portal</h5>

                                    <div class="form-field full-width">
                                        <label>
                                            <input v-model="config.core.admin_portal.allow_unauthenticated_access" type="checkbox" />
                                            Allow Unauthenticated Access to Admin Portal &#9888;
                                            <span class="help-icon" data-tooltip="When enabled, users can access the admin portal without authentication, which can be nice in local development environments. This is not recommended for production environments unless secured by other means.">?</span>
                                        </label>
                                    </div>
                                </div>
                            </div>
                        </div>

                        <!-- Telemetry Settings -->
                        <div class="binding-item">
                            <div class="item-header compact" @click="toggleCoreSubsection('telemetry')">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isCoreSubsectionExpanded('telemetry') }">▶</span>
                                    <span class="hierarchy-indicator">📊</span>
                                    <h4>Telemetry</h4>
                                </div>
                            </div>

                            <div v-if="isCoreSubsectionExpanded('telemetry')" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field full-width">
                                        <label
                                            >Bearer Token <span class="help-icon" data-tooltip="The bearer token required to access the telemetry endpoints on the telemetry binding (port 8001). When set, a dedicated TLS binding is created automatically. Leave empty to disable the telemetry endpoints.">?</span> <span class="admin-badge admin-badge-no-upper">RANDOM SUGGESTION: {{ suggestedTelemetryToken }}</span></label
                                        >
                                        <input v-model="config.core.telemetry.bearer_token" type="text" placeholder="Enter bearer token for telemetry endpoints" />
                                    </div>
                                </div>
                            </div>
                        </div>

                        <!-- Gzip Settings -->
                        <div class="binding-item">
                            <div class="item-header compact" @click="toggleCoreSubsection('gzip')">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isCoreSubsectionExpanded('gzip') }">▶</span>
                                    <span class="hierarchy-indicator">📦</span>
                                    <h4>Gzip Compression</h4>
                                    <span v-if="config.core.gzip.is_enabled" class="default-badge">ENABLED</span>
                                    <span v-else class="admin-badge">DISABLED</span>
                                    <span class="item-summary">({{ config.core.gzip.compressible_content_types?.length || 0 }} content types)</span>
                                </div>
                            </div>

                            <div v-if="isCoreSubsectionExpanded('gzip')" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field full-width">
                                        <label>
                                            <input v-model="config.core.gzip.is_enabled" type="checkbox" />
                                            Enable Gzip Compression
                                        </label>
                                    </div>
                                    <div class="form-field full-width">
                                        <label>Compressible Content Types</label>
                                        <TagInput v-model="config.core.gzip.compressible_content_types" placeholder="Add content type and press Enter... (e.g. text/html)" />
                                    </div>
                                </div>
                            </div>
                        </div>

                        <!-- TLS Settings -->
                        <div class="binding-item">
                            <div class="item-header compact" @click="toggleCoreSubsection('tlsSettings')">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isCoreSubsectionExpanded('tlsSettings') }">▶</span>
                                    <span class="hierarchy-indicator">🔒</span>
                                    <h4>TLS Settings</h4>
                                    <span class="admin-badge" v-if="config.core.tls_settings?.use_staging_server">Staging</span>
                                    <span class="admin-badge" v-if="!config.core.tls_settings?.use_staging_server">Production</span>
                                </div>
                            </div>

                            <div v-if="isCoreSubsectionExpanded('tlsSettings')" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field full-width">
                                        <label>
                                            <input v-model="config.core.tls_settings.use_staging_server" type="checkbox" />
                                            Use LetsEncrypt Staging Server
                                            <span class="help-icon" data-tooltip="Enable to use the LetsEncrypt staging environment for testing (avoids production rate limits). Do not use for real traffic.">?</span>
                                        </label>
                                    </div>
                                </div>
                            </div>
                        </div>

                        <!-- Logging Settings -->
                        <div class="binding-item">
                            <div class="item-header compact" @click="toggleCoreSubsection('logging')">
                                <div class="header-left">
                                    <span class="section-icon" :class="{ expanded: isCoreSubsectionExpanded('logging') }">▶</span>
                                    <span class="hierarchy-indicator">🧾</span>
                                    <h4>Logging</h4>
                                    <span v-if="config.core.logging?.log_rotation_enabled" class="default-badge">ROTATION ENABLED</span>
                                    <span v-else class="admin-badge">ROTATION DISABLED</span>
                                    <span class="admin-badge" v-if="config.core.logging?.rotate_by_time && config.core.logging?.log_time_rotation_type">(TIME INTERVAL: {{ config.core.logging.log_time_rotation_type }})</span>
                                    <span class="admin-badge" v-if="config.core.logging?.rotate_by_size && config.core.logging?.max_log_file_size_mb">(ROTATE BY SIZE: {{ config.core.logging.max_log_file_size_mb }} MB)</span>
                                    <span class="admin-badge" v-if="config.core.logging?.delete_old_logs && config.core.logging?.max_log_age_days">(DELETE AFTER: {{ config.core.logging.max_log_age_days }} DAYS)</span>
                                    <span class="admin-badge" v-if="appPaths?.logs_dir">LOG PATH: {{ appPaths.logs_dir }}</span>
                                </div>
                            </div>

                            <div v-if="isCoreSubsectionExpanded('logging')" class="item-content">
                                <div class="form-grid compact">
                                    <div class="form-field full-width">
                                        <label>
                                            <input v-model="config.core.logging.log_rotation_enabled" type="checkbox" />
                                            Enable Log Rotation
                                            <span class="help-icon" data-tooltip="Master toggle for log rotation settings. When disabled, logs will grow indefinitely.">?</span>
                                        </label>
                                    </div>

                                    <hr />

                                    <div class="form-field">
                                        <label>
                                            <input v-model="config.core.logging.rotate_by_size" type="checkbox" />
                                            Rotate By Size
                                            <span class="help-icon" data-tooltip="Rotate logs when they reach the maximum size.">?</span>
                                        </label>
                                    </div>
                                    <div class="form-field">
                                        <label>Max Log File Size (MB) <span class="help-icon" data-tooltip="Maximum log file size before rotation occurs (in MB).">?</span></label>
                                        <input v-model.number="config.core.logging.max_log_file_size_mb" type="number" min="1" />
                                    </div>

                                    <hr />

                                    <div class="form-field">
                                        <label>
                                            <input v-model="config.core.logging.rotate_by_time" type="checkbox" />
                                            Rotate By Time
                                            <span class="help-icon" data-tooltip="Rotate logs on a fixed time schedule.">?</span>
                                        </label>
                                    </div>
                                    <div class="form-field">
                                        <label>Rotation Interval <span class="help-icon" data-tooltip="Frequency for time-based log rotation.">?</span></label>
                                        <select v-model="config.core.logging.log_time_rotation_type">
                                            <option value="daily">Daily</option>
                                            <option value="weekly">Weekly</option>
                                            <option value="monthly">Monthly</option>
                                        </select>
                                    </div>

                                    <hr />

                                    <div class="form-field">
                                        <label>
                                            <input v-model="config.core.logging.delete_old_logs" type="checkbox" />
                                            Delete Old Logs
                                            <span class="help-icon" data-tooltip="Automatically delete logs older than the configured maximum age.">?</span>
                                        </label>
                                    </div>
                                    <div class="form-field">
                                        <label>Max Log Age (days) <span class="help-icon" data-tooltip="Maximum age of logs before deletion (in days).">?</span></label>
                                        <input v-model.number="config.core.logging.max_log_age_days" type="number" min="1" />
                                    </div>
                                </div>
                            </div>
                        </div>
                    </div>
                </div>
            </div>
        </div>
    </div>
</template>

<style scoped>
.config-editor {
    background: #ffffff;
    border-radius: 12px;
    box-shadow: 0 20px 40px rgba(0, 0, 0, 0.1);
    border: 1px solid #e5e7eb;
    max-height: 90vh;
    display: flex;
    flex-direction: column;
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
}

.config-editor-inline {
    background: transparent;
    border: none;
    box-shadow: none;
    overflow: visible;
    max-height: none;
    display: flex;
    flex-direction: column;
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
}

/* New visual hierarchy styles */
.section-title-icon {
    font-size: 1.25rem;
    margin-right: 0.5rem;
}

.hierarchy-indicator {
    font-size: 1rem;
    margin-right: 0.75rem;
    opacity: 0.8;
}

.header-left {
    display: flex;
    align-items: center;
    gap: 0.5rem;
}

.max500 {
    max-width: 500px;
}

hr {
    margin: 25px 0;
    border: none;
    border-top: 1px solid #10b981;
}

.width-auto-fit {
    width: fit-content;
}

.binding-summary,
.site-summary {
    font-size: 0.75rem;
    color: #6b7280;
    background: #f3f4f6;
    padding: 0.25rem 0.5rem;
    border-radius: 4px;
    font-family: monospace;
}

.admin-badge,
.default-badge,
.tls-badge {
    font-size: 0.65rem;
    font-weight: 700;
    padding: 0.25rem 0.5rem;
    border-radius: 4px;
    text-transform: uppercase;
    letter-spacing: 0.5px;
}

.admin-badge {
    background: #ddd6fe;
    color: #6b21a8;
}

.admin-badge-no-upper {
    text-transform: none;
}

.default-badge {
    background: #dbeafe;
    color: #1d4ed8;
}

.tls-badge {
    background: #d1fae5;
    color: #065f46;
}

.empty-state-section {
    text-align: center;
    padding: 2rem 1.5rem;
    color: #6b7280;
    background: #f9fafb;
    margin: 1rem;
    border-radius: 8px;
    border: 2px dashed #e5e7eb;
}

.empty-state-section.small {
    padding: 1.5rem 1rem;
    margin: 0.75rem;
}

.empty-state-section .empty-icon {
    font-size: 2rem;
    margin-bottom: 0.75rem;
}

.empty-state-section.small .empty-icon {
    font-size: 1.5rem;
    margin-bottom: 0.5rem;
}

.empty-state-section p {
    margin: 0 0 1rem 0;
    font-weight: 500;
}

/* Compact styles */
.item-header.compact {
    padding: 0.1rem 1rem;
    cursor: pointer;
    min-height: 40px;
}

.item-header.compact:hover {
    background: linear-gradient(135deg, #f1f5f9 0%, #e2e8f0 100%);
}

.subsection-header.compact {
    margin: 1rem 1rem 0.75rem 1rem;
    padding-bottom: 0.375rem;
}

.form-grid.compact {
    padding: 0rem 1rem;
    gap: 1rem;
    width: fit-content;
    min-width: 600px;
}

.feature-list {
    box-sizing: border-box;
    width: 100%;
    max-width: 600px;
    padding: 0 1rem;
}

.feature-list .list-item.key-value {
    grid-template-columns: minmax(0, 1fr) minmax(0, 1fr) auto;
}

.feature-list .list-item input {
    min-width: 0;
}

.form-field.checkbox-grid.compact {
    padding: 0.75rem;
    gap: 1.5rem;
    min-width: auto;
    width: fit-content;
}

.form-field select {
    margin-bottom: 1rem;
    inline-size: fit-content;
}

.list-field.compact {
    margin: 1rem 0rem;
    padding: 1rem;
}

.remove-button.compact {
    padding: 0.2rem 0.75rem;
    font-size: 0.8rem;
}

.remove-button.compact.small {
    padding: 0.175rem 0.625rem;
    font-size: 0.75rem;
    min-height: 30px;
}

.item-summary {
    font-size: 0.75rem;
    color: #6b7280;
    background: #f9fafb;
    padding: 0.25rem 0.5rem;
    border-radius: 4px;
    font-weight: 500;
}

.item-content {
    background: #fefefe;
    border-top: 1px solid #f1f5f9;
    padding: 20px 0px;
}

.config-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 1.5rem 2rem;
    background: linear-gradient(135deg, #667eea 0%, #764ba2 100%);
    color: white;
    border-bottom: none;
}

.inline-config-header {
    display: flex;
    justify-content: flex-end;
    align-items: center;
    padding: 0 0 1rem 0;
    background: transparent;
    margin-bottom: 1rem;
}

.config-header h2 {
    margin: 0;
    color: white;
    font-size: 1.5rem;
    font-weight: 700;
}

.config-actions {
    display: flex;
    gap: 1rem;
    align-items: center;
}

.inline-config-actions {
    display: flex;
    gap: 0.75rem;
    align-items: center;
}

.save-button {
    padding: 0.75rem 1.5rem;
    background: linear-gradient(135deg, #10b981, #059669);
    color: white;
    border: none;
    border-radius: 8px;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.2s ease;
    box-shadow: 0 2px 4px rgba(16, 185, 129, 0.2);
}

.save-button.inline {
    padding: 0.625rem 1.25rem;
    font-size: 0.875rem;
    box-shadow: 0 1px 3px rgba(16, 185, 129, 0.2);
    background: linear-gradient(135deg, #059669, #047857);
}

.save-button:disabled {
    background: #9ca3af;
    cursor: not-allowed;
    box-shadow: none;
}

.save-button:not(:disabled):hover {
    transform: translateY(-2px);
    box-shadow: 0 8px 16px rgba(16, 185, 129, 0.3);
}

.save-button.inline:not(:disabled):hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 12px rgba(16, 185, 129, 0.2);
}

.reset-button {
    padding: 0.75rem 1.5rem;
    background: #f59e0b;
    color: white;
    border: none;
    border-radius: 8px;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.2s ease;
    box-shadow: 0 2px 4px rgba(245, 158, 11, 0.2);
}

.reset-button.inline {
    padding: 0.625rem 1.25rem;
    font-size: 0.875rem;
    box-shadow: 0 1px 3px rgba(245, 158, 11, 0.2);
    background: #d97706;
}

.reset-button.inline:hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 8px rgba(245, 158, 11, 0.2);
}

.reset-button:hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 8px rgba(245, 158, 11, 0.3);
}

.close-button {
    padding: 0.75rem 1.5rem;
    background: rgba(255, 255, 255, 0.2);
    color: white;
    border: 1px solid rgba(255, 255, 255, 0.3);
    border-radius: 8px;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.2s ease;
}

.close-button:hover {
    background: rgba(255, 255, 255, 0.3);
    transform: translateY(-1px);
}

.config-form {
    flex: 1;
    overflow-y: auto;
    padding: 0;
    background: transparent;
}

.config-editor .config-form {
    padding: 1.5rem;
    background: #f8fafc;
}

.success-message {
    background: #ecfdf5;
    border-left: 4px solid #10b981;
    color: #065f46;
    padding: 1rem 1.5rem;
    border-radius: 8px;
    margin-bottom: 1.5rem;
    font-weight: 500;
}

.form-error-message {
    background: #fef2f2;
    border-left: 4px solid #ef4444;
    color: #dc2626;
    padding: 1rem 1.5rem;
    border-radius: 8px;
    margin-bottom: 1.5rem;
    font-weight: 500;
}

.save-error-message {
    background: #fef2f2;
    border: 2px solid #ef4444;
    color: #dc2626;
    padding: 1.5rem;
    border-radius: 12px;
    margin-bottom: 1.5rem;
    box-shadow: 0 4px 12px rgba(239, 68, 68, 0.1);
}

.save-error-message .error-header {
    display: flex;
    align-items: baseline;
    gap: 0.75rem;
    margin-bottom: 1rem;
    font-size: 1.1rem;
}

.save-error-message .error-icon {
    font-size: 1.5rem;
}

.save-error-message .error-help {
    margin-top: 1rem;
    margin-bottom: 0;
    font-style: italic;
    color: #b91c1c;
    font-size: 0.9rem;
}

.save-error-list {
    margin: 0.75rem 0 0 1.25rem;
    padding: 0;
}

.save-error-list li {
    margin: 0.25rem 0;
}

.form-error-message .error-details,
.save-error-message .error-details {
    margin: 0.5rem 0 0 0;
    font-family: inherit;
    white-space: pre-wrap;
    line-height: 1.5;
    background: rgba(0, 0, 0, 0.05);
    padding: 0.75rem;
    border-radius: 6px;
    font-size: 0.875rem;
}

.changes-indicator {
    background: #fffbeb;
    border-left: 4px solid #f59e0b;
    color: #92400e;
    padding: 1rem 1.5rem;
    border-radius: 8px;
    margin-bottom: 1.5rem;
    text-align: left;
    font-weight: 600;
}

.config-section {
    margin-bottom: 1.5rem;
    background: white;
    border-radius: 12px;
    box-shadow: 0 2px 8px rgba(0, 0, 0, 0.04);
    border: 1px solid #e5e7eb;
}

.config-editor-inline .config-section {
    background: white;
    border-radius: 8px;
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.02);
    border: 1px solid #f1f5f9;
    margin-bottom: 1rem;
}

.config-editor-inline .config-section:last-child {
    margin-bottom: 0;
}

.section-header {
    display: flex;
    align-items: center;
    gap: 1rem;
    padding: 1rem 1.5rem;
    background: #ffffff;
    cursor: pointer;
    border-bottom: 1px solid #f1f5f9;
    transition: all 0.2s ease;
}

.section-header:hover {
    background: #f8fafc;
}

.section-icon {
    transition: transform 0.3s ease;
    font-size: 0.75rem;
    color: #667eea;
    font-weight: bold;
}

.section-icon.expanded {
    transform: rotate(90deg);
}

.section-header h3 {
    margin: 0;
    flex: 1;
    color: #1e293b;
    font-size: 1.125rem;
    font-weight: 700;
}

.section-content {
    padding: 0;
    background: #fafbfc;
}

.section-top-margin {
    margin-top: 20px;
}

.server-item {
    margin: 1rem;
    background: white;
    border-radius: 8px;
    border-left: 4px solid #3b82f6;
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.05);
}

.binding-item {
    margin: 0.75rem 1rem;
    background: #f8fafc;
    border-radius: 8px;
    border-left: 3px solid #10b981;
}

.site-item {
    margin: 0.5rem 0.75rem;
    background: #ffffff;
    border-radius: 6px;
    border-left: 2px solid #f59e0b;
}

.item-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 1rem 1.25rem;
    background: linear-gradient(135deg, #f8fafc 0%, #e2e8f0 100%);
    border-bottom: 1px solid #e2e8f0;
}

.server-item .item-header {
    background: linear-gradient(135deg, #eff6ff 0%, #dbeafe 100%);
    border-left: 4px solid #3b82f6;
    margin-left: -4px;
}

.binding-item .item-header {
    background: linear-gradient(135deg, #f0fdf4 0%, #dcfce7 100%);
    border-left: 3px solid #10b981;
    margin-left: -3px;
}

.site-item .item-header {
    background: linear-gradient(135deg, #fffbeb 0%, #fef3c7 100%);
    border-left: 2px solid #f59e0b;
    margin-left: -2px;
}

.item-header h4,
.item-header h5,
.item-header h6 {
    margin: 0;
    font-weight: 700;
}

.item-header h4 {
    color: #1e40af;
    font-size: 1.1rem;
}

.item-header h5 {
    color: #047857;
    font-size: 1rem;
}

.item-header h6 {
    color: #92400e;
    font-size: 0.95rem;
}

.subsection-header {
    display: flex;
    align-items: center;
    margin: 1rem 1.25rem 0.75rem 1.25rem;
    padding-bottom: 0.375rem;
    border-bottom: 2px solid #e2e8f0;
}

.subsection-header.compact {
    cursor: pointer;
    padding: 0.75rem 1rem;
    margin: 0;
    border-radius: 6px;
    transition: background 0.2s ease;
    border: 0;
}

.subsection-header.compact:hover {
    background: #f8fafc;
}

.subsection-content {
    padding: 1rem 1.25rem;
}

/* Tag Field Styles */
.tag-field {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem;
    padding: 0.75rem;
    border: 2px solid #e2e8f0;
    border-radius: 8px;
    background: #f8fafc;
    min-height: 48px;
    align-items: center;
    transition: all 0.2s ease;
}

.tag-field:focus-within {
    border-color: #3b82f6;
    background: white;
    box-shadow: 0 0 0 3px rgba(59, 130, 246, 0.1);
}

.tag-item {
    display: inline-flex;
    align-items: center;
    gap: 1rem;
    padding: 0.375rem 0.625rem;
    background: linear-gradient(135deg, #3b82f6 0%, #2563eb 100%);
    color: white;
    border-radius: 6px;
    font-size: 0.875rem;
    font-weight: 500;
    line-height: 1.25;
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.1);
    transition: all 0.2s ease;
}

.tag-item:hover {
    transform: translateY(-1px);
    box-shadow: 0 2px 4px rgba(0, 0, 0, 0.15);
}

.tag-remove-button {
    display: flex;
    align-items: center;
    justify-content: center;
    background: rgba(255, 255, 255, 0.2);
    border: none;
    color: white;
    cursor: pointer;
    padding: 0.125rem;
    width: 18px;
    height: 18px;
    border-radius: 3px;
    font-size: 0.875rem;
    line-height: 1;
    transition: all 0.2s ease;
}

.tag-remove-button:hover {
    background: rgba(255, 255, 255, 0.3);
    transform: scale(1.1);
}

.tag-input {
    flex: 1;
    min-width: 150px;
    border: none;
    outline: none;
    padding: 0.375rem 0.5rem;
    font-size: 0.875rem;
    background: transparent;
    color: #1e293b;
}

.tag-input::placeholder {
    color: #94a3b8;
}

.subsection-header h5,
.subsection-header h6 {
    margin: 0;
    color: #475569;
    font-weight: 600;
    font-size: 0.95rem;
    text-transform: uppercase;
    letter-spacing: 0.5px;
}

.add-button {
    padding: 0.5rem 1rem;
    background: linear-gradient(135deg, #3b82f6, #2563eb);
    color: white;
    border: none;
    border-radius: 6px;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.2s ease;
    font-size: 0.875rem;
    box-shadow: 0 1px 3px rgba(59, 130, 246, 0.3);
}

.add-button:hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 12px rgba(59, 130, 246, 0.4);
}

.add-button.small {
    padding: 0.275rem 0.55rem;
    font-size: 12px;
}

.remove-button {
    background: linear-gradient(135deg, #ef4444, #dc2626);
    color: white;
    border: none;
    border-radius: 6px;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.2s ease;
    font-size: 0.875rem;
    padding: 0.5rem 1rem;
    box-shadow: 0 1px 3px rgba(239, 68, 68, 0.3);
}

.remove-button:hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 12px rgba(239, 68, 68, 0.4);
}

.remove-button.small {
    padding: 0.375rem 0.75rem;
    font-size: 0.8rem;
}

.remove-button:disabled {
    background: #9ca3af;
    cursor: not-allowed;
    opacity: 0.5;
}

.remove-button:disabled:hover {
    transform: none;
    box-shadow: none;
}

.form-grid {
    gap: 1.5rem;
}

.form-field {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
    margin-bottom: 1rem;
}

.form-field.small-field {
    min-width: 140px;
    max-width: 180px;
}

.form-field.full-width {
    grid-column: 1 / -1;
}

.form-field.half-width {
    min-width: 200px;
}

.form-field.checkbox-grid {
    display: flex;
    flex-wrap: wrap;
    flex-direction: row;
    gap: 2rem;
    padding: 1rem;
    background: #f8fafc;
    border-radius: 8px;
    border: 1px solid #e2e8f0;
}

.form-field label {
    font-weight: 600;
    color: #374151;
    display: flex;
    align-items: center;
    font-size: 0.875rem;
    margin-bottom: 0.25rem;
}

.form-field input[type='text'],
.form-field input[type='number'] {
    padding: 0.375rem;
    border: 2px solid #e5e7eb;
    border-radius: 8px;
    font-size: 0.875rem;
    transition: all 0.2s ease;
    background: white;
}

.form-field input[type='number'] {
    max-width: 100px;
}

.form-field input[type='text']:focus,
.form-field input[type='number']:focus {
    outline: none;
    border-color: #667eea;
    box-shadow: 0 0 0 3px rgba(102, 126, 234, 0.1);
}

.form-field input[type='checkbox'] {
    margin: 0;
    width: 18px;
    height: 18px;
    accent-color: #667eea;
    margin-right: 10px;
}

.list-field {
    margin: 1rem 1.25rem;
    background: white;
    padding: 1.25rem;
    border-radius: 8px;
    border: 1px solid #e2e8f0;
}

.list-field label {
    font-weight: 700;
    color: #1e293b;
    margin-bottom: 1rem;
    display: block;
    font-size: 0.775rem;
    text-transform: uppercase;
    letter-spacing: 0.5px;
}

.list-items {
    display: flex;
    flex-direction: column;
    gap: 0.75rem;
    margin-bottom: 1rem;
}

.list-item {
    display: flex;
    gap: 0.75rem;
    align-items: center;
    padding: 0.5rem;
    background: #f8fafc;
    border-radius: 6px;
    border: 1px solid #e2e8f0;
}

.list-item input {
    flex: 1;
    padding: 0.45rem;
    border: 2px solid #e5e7eb;
    border-radius: 6px;
    font-size: 0.875rem;
    background: white;
    transition: all 0.2s ease;
}

.list-item input:focus {
    outline: none;
    border-color: #667eea;
    box-shadow: 0 0 0 3px rgba(102, 126, 234, 0.1);
}

.remove-item-button {
    padding: 0.5rem;
    background: #ef4444;
    color: white;
    border: none;
    border-radius: 6px;
    cursor: pointer;
    font-weight: bold;
    font-size: 1rem;
    width: 32px;
    height: 32px;
    display: flex;
    align-items: center;
    justify-content: center;
    transition: all 0.2s ease;
}

.remove-item-button:hover {
    background: #dc2626;
    transform: scale(1.1);
}

.add-item-button {
    padding: 0.75rem 1.25rem;
    background: linear-gradient(135deg, #10b981, #059669);
    color: white;
    border: none;
    border-radius: 6px;
    cursor: pointer;
    font-weight: 600;
    font-size: 0.875rem;
    transition: all 0.2s ease;
    box-shadow: 0 1px 3px rgba(16, 185, 129, 0.3);
    margin-top: 0.5rem;
}

.add-item-button:hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 12px rgba(16, 185, 129, 0.4);
}

.loading-message {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 1rem;
    padding: 3rem;
    color: #6b7280;
}

.loading-spinner {
    width: 20px;
    height: 20px;
    border: 2px solid #f3f3f3;
    border-top: 2px solid #667eea;
    border-radius: 50%;
    animation: spin 1s linear infinite;
}

.error-message {
    background: #fee2e2;
    border: 1px solid #fecaca;
    color: #dc2626;
    padding: 1rem;
    border-radius: 10px;
    text-align: center;
    margin: 1rem;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 1rem;
    flex-direction: column;
}

.error-message .error-details {
    margin: 0;
    font-family: inherit;
    white-space: pre-wrap;
    text-align: left;
    background: rgba(0, 0, 0, 0.05);
    padding: 0.75rem;
    border-radius: 4px;
    font-size: 0.875rem;
    line-height: 1.5;
    max-width: 100%;
    overflow-x: auto;
}

.retry-button,
.load-button {
    padding: 0.5rem 1rem;
    background: #667eea;
    color: white;
    border: none;
    border-radius: 8px;
    cursor: pointer;
    font-weight: 600;
}

.empty-state {
    display: flex;
    justify-content: center;
    align-items: center;
    padding: 3rem;
}

@keyframes spin {
    0% {
        transform: rotate(0deg);
    }
    100% {
        transform: rotate(360deg);
    }
}

/* Responsive design */
@media (max-width: 768px) {
    .config-header {
        flex-direction: column;
        gap: 1rem;
        text-align: center;
    }

    .config-actions {
        flex-wrap: wrap;
        justify-content: center;
    }

    .form-grid {
        grid-template-columns: 1fr;
    }

    .form-field.checkbox-grid {
        grid-template-columns: 1fr;
    }
}

/* Two column layout for hostnames and index files */
.two-column-layout {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 1rem;
    margin: 1rem 0rem;
}

/* Three column layout for lists */
.three-column-layout {
    display: grid;
    grid-template-columns: 1fr 1fr 1fr;
    gap: 1.5rem;
    margin-bottom: 1rem;
}

.third-width {
    min-width: 200px;
}

/* TLS Settings Section */
.subsection-title {
    margin: 0 0 1rem 0;
    font-size: 0.875rem;
    font-weight: 700;
    color: #1e293b;
    text-transform: uppercase;
    letter-spacing: 0.5px;
}

.tls-grid {
    padding: 0;
    background: transparent;
    max-width: none;
    grid-template-columns: 1fr 1fr;
}

.tls-grid .form-field:nth-child(3),
.tls-grid .form-field:nth-child(4) {
    grid-column: span 2;
}

.tls-grid-full {
    display: flex;
    flex-direction: column;
    gap: 1rem;
    margin: 1rem;
}

.tls-paths-row {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 1rem;
}

.tls-content-row {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 1rem;
}

@media (max-width: 1024px) {
    .tls-grid .form-field:nth-child(3),
    .tls-grid .form-field:nth-child(4) {
        grid-column: span 1;
    }

    .tls-paths-row {
        grid-template-columns: 1fr;
    }

    .tls-content-row {
        grid-template-columns: 1fr;
    }
}

.tls-content-textarea {
    padding: 0.75rem;
    border: 2px solid #e5e7eb;
    border-radius: 8px;
    font-size: 0.875rem;
    font-family: 'Monaco', 'Menlo', 'Ubuntu Mono', monospace;
    line-height: 1.4;
    resize: vertical;
    min-height: 120px;
    background: white;
    transition: all 0.2s ease;
}

.tls-content-textarea:focus {
    outline: none;
    border-color: #667eea;
    box-shadow: 0 0 0 3px rgba(102, 126, 234, 0.1);
}

.tls-content-textarea::placeholder {
    color: #9ca3af;
    font-size: 0.8rem;
}

/* Request Processing Section */
.request-processing-section,
.processors-section,
.tls-settings-section,
.logging-settings-section,
.features-section {
    margin: 1rem 1rem;
    padding: 5px;
    background: #f8fafc;
    border-radius: 8px;
    border: 1px solid #e2e8f0;
}

.processors-toolbar {
    display: flex;
    gap: 0.5rem;
    margin: 0 0 0 20px;
    flex-wrap: wrap;
}

.features-section > .subsection-header {
    flex-wrap: wrap;
    gap: 0.5rem;
}

.features-toolbar {
    align-items: center;
    min-width: 0;
}

.feature-badge {
    padding: 0.275rem 0.55rem;
    border-radius: 6px;
    background: #d1fae5;
    color: #065f46;
    font-size: 12px;
    font-weight: 600;
}

.visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    padding: 0;
    margin: -1px;
    overflow: hidden;
    clip: rect(0, 0, 0, 0);
    white-space: nowrap;
    border: 0;
}

.processor-item {
    background: white;
    border-radius: 8px;
    border: 1px solid #e2e8f0;
    margin: 0.75rem 1rem;
}

.processor-item .item-header {
    background: linear-gradient(135deg, #fefcfb 0%, #f3f4f6 100%);
    border-left: 3px solid #8b5cf6;
    margin-left: -3px;
}

.processor-item .item-header h6 {
    margin: 0;
    font-weight: 700;
    color: #6b21a8;
    font-size: 0.9rem;
}

.processor-config {
    padding: 0;
}

.info-field {
    margin: 1rem 1rem;
    padding: 0.75rem;
    background: #f0f9ff;
    border: 1px solid #bae6fd;
    border-radius: 6px;
    color: #0c4a6e;
    font-size: 0.875rem;
}

.info-field p {
    margin: 0;
}

.info-field strong {
    color: #0369a1;
}

/* Binding associations list styling */
.binding-associations-list {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
}

/* Associated bindings section */
.associated-bindings-section {
    margin: 1rem 1.25rem;
    padding: 1.25rem;
    background: #f0f9ff;
    border-radius: 8px;
    border: 1px solid #bae6fd;
}

.binding-associations-flex {
    display: flex;
    flex-direction: row;
    flex-wrap: wrap;
    gap: 0.75rem;
}

.checkbox-association-flex {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.5rem 0.75rem;
    background: white;
    border-radius: 6px;
    border: 1px solid #e0f2fe;
    cursor: pointer;
    transition: all 0.2s ease;
    white-space: nowrap;
}

.checkbox-association-flex:hover {
    background: #f8fafc;
    border-color: #0ea5e9;
    box-shadow: 0 2px 4px rgba(14, 165, 233, 0.1);
}

.checkbox-association-flex input[type='checkbox'] {
    margin: 0;
    width: 16px;
    height: 16px;
    accent-color: #0ea5e9;
}

/* Admin portal specific layout */
.admin-portal-layout {
    display: grid;
    grid-template-columns: 140px 140px 1fr 1fr;
    grid-template-areas:
        'checkbox checkbox checkbox checkbox'
        'ip port webroot indexfile';
    gap: 1rem;
    align-items: end;
}

.admin-portal-layout .form-field:nth-child(1) {
    grid-area: checkbox;
    align-self: start;
    margin-bottom: 0.5rem;
}

.admin-portal-layout .form-field:nth-child(2) {
    grid-area: ip;
}

.admin-portal-layout .form-field:nth-child(3) {
    grid-area: port;
}

.admin-portal-layout .form-field:nth-child(4) {
    grid-area: webroot;
}

.admin-portal-layout .form-field:nth-child(5) {
    grid-area: indexfile;
}

/* Subsection styles */
.subsection {
    background: #f8fafc;
    border: 1px solid #e2e8f0;
    border-radius: 8px;
    padding: 1.5rem;
    margin: 1rem 0;
}

.subsection-header {
    display: flex;
    align-items: center;
    margin-bottom: 1rem;
    padding-bottom: 0.75rem;
    border-bottom: 1px solid #e2e8f0;
}

.subsection-header h4 {
    margin: 0;
    font-size: 1.1rem;
    font-weight: 600;
    color: #374151;
}

/* Array field styles */
.array-field {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
}

.array-item {
    display: flex;
    align-items: center;
    gap: 0.5rem;
}

.array-item input {
    flex: 1;
}

/* Binding associations styles */
.checkbox-grid-associations {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(250px, 1fr));
    gap: 0.75rem;
    margin-top: 0.5rem;
}

.checkbox-association {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.5rem;
    background: #f8fafc;
    border-radius: 6px;
    border: 1px solid #e2e8f0;
    cursor: pointer;
    transition: all 0.2s ease;
}

.checkbox-association:hover {
    background: #f1f5f9;
    border-color: #cbd5e1;
}

.checkbox-association input[type='checkbox'] {
    margin: 0;
    width: 16px;
    height: 16px;
    accent-color: #667eea;
}

.empty-association-warning {
    margin-top: 1rem;
    padding: 0.75rem;
    background: #fef3c7;
    border: 1px solid #f59e0b;
    border-radius: 6px;
    color: #92400e;
    font-size: 0.875rem;
    font-weight: 500;
}

.empty-association-warning-inline {
    grid-column: 1 / -1;
    margin-top: 0.5rem;
    padding: 0.5rem 0.75rem;
    background: #fef3c7;
    border: 1px solid #f59e0b;
    border-radius: 6px;
    color: #92400e;
    font-size: 0.875rem;
    font-weight: 500;
}

@media (max-width: 1024px) {
    .three-column-layout {
        grid-template-columns: 1fr 1fr;
    }
}

@media (max-width: 768px) {
    .two-column-layout {
        grid-template-columns: 1fr;
    }

    .three-column-layout {
        grid-template-columns: 1fr;
    }

    .tls-grid {
        grid-template-columns: 1fr;
    }

    .admin-portal-layout {
        grid-template-columns: 1fr;
        grid-template-areas:
            'checkbox'
            'ip'
            'port';
    }

    .checkbox-grid-associations {
        grid-template-columns: 1fr;
    }

    .binding-associations-flex {
        flex-direction: column;
    }

    .checkbox-association-flex {
        justify-content: flex-start;
    }
}

/* Top Actions */
.top-actions {
    margin-bottom: 0;
    padding-bottom: 0;
    border-bottom: 1px solid #f1f5f9;
}

/* Bottom Actions */
.bottom-actions {
    margin-top: 2rem;
    padding-top: 1.5rem;
    border-top: 2px solid #e5e7eb;
}

.config-editor-inline .bottom-actions {
    border-top: 1px solid #f1f5f9;
    margin-top: 1.5rem;
    padding-top: 1rem;
}

.top-buttons,
.bottom-buttons {
    display: flex;
    gap: 0.75rem;
    align-items: center;
    margin-bottom: 1rem;
}

.save-button.top,
.save-button.bottom,
.reset-button.top,
.reset-button.bottom {
    padding: 0.75rem 1.5rem;
    font-size: 0.875rem;
    border-radius: 8px;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.2s ease;
    border: none;
}

.save-button.top,
.save-button.bottom {
    background: linear-gradient(135deg, #059669, #047857);
    color: white;
    box-shadow: 0 1px 3px rgba(16, 185, 129, 0.2);
}

.save-button.top:not(:disabled):hover,
.save-button.bottom:not(:disabled):hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 12px rgba(16, 185, 129, 0.2);
}

.reset-button.top,
.reset-button.bottom {
    background: #d97706;
    color: white;
    box-shadow: 0 1px 3px rgba(245, 158, 11, 0.2);
}

.reset-button.top:hover,
.reset-button.bottom:hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 8px rgba(245, 158, 11, 0.2);
}

.save-button.top:disabled,
.save-button.bottom:disabled,
.reset-button.top:disabled,
.reset-button.bottom:disabled {
    background: #9ca3af;
    cursor: not-allowed;
    box-shadow: none;
}

.save-button.top:disabled:hover,
.save-button.bottom:disabled:hover,
.reset-button.top:disabled:hover,
.reset-button.bottom:disabled:hover {
    transform: none;
    box-shadow: none;
}

.changes-indicator-top,
.changes-indicator-bottom {
    display: inline-block;
    background: #fffbeb;
    border: 1px solid #f59e0b;
    color: #92400e;
    padding: 0.5rem 1rem;
    border-radius: 6px;
    font-size: 0.875rem;
    font-weight: 600;
    width: auto;
}

@media (max-width: 768px) {
    .top-buttons,
    .bottom-buttons {
        flex-direction: column;
        align-items: stretch;
    }

    .save-button.top,
    .save-button.bottom,
    .reset-button.top,
    .reset-button.bottom {
        width: 100%;
    }
}

/* Request Handler Specific Styles */
.handler-type-badge {
    font-size: 0.65rem;
    font-weight: 700;
    padding: 0.25rem 0.5rem;
    border-radius: 4px;
    text-transform: uppercase;
    letter-spacing: 0.5px;
    background: #f3e8ff;
    color: #7c3aed;
}

.priority-badge {
    font-size: 0.65rem;
    font-weight: 600;
    padding: 0.25rem 0.5rem;
    border-radius: 4px;
    background: #fef3c7;
    color: #92400e;
}

.priority-controls {
    display: inline-flex;
    gap: 0.25rem;
    align-items: center;
}

.priority-adjust-button {
    padding: 0.1rem 0.35rem;
    font-size: 0.7rem;
    line-height: 1;
    border-radius: 4px;
    border: 1px solid #f59e0b;
    background: #fef3c7;
    color: #92400e;
    cursor: pointer;
}

.priority-adjust-button:hover {
    background: #fde68a;
}

.handler-select {
    flex: 1;
    padding: 0.45rem;
    border: 2px solid #e5e7eb;
    border-radius: 6px;
    font-size: 0.875rem;
    background: white;
    transition: all 0.2s ease;
}

.handler-select:focus {
    outline: none;
    border-color: #667eea;
    box-shadow: 0 0 0 3px rgba(102, 126, 234, 0.1);
}

.doc-link {
    margin-bottom: 0.75rem;
    font-size: 0.8rem;
}

.doc-link a {
    color: #667eea;
    text-decoration: none;
    font-weight: 500;
    transition: all 0.2s ease;
}

.doc-link a:hover {
    color: #764ba2;
    text-decoration: underline;
}

.form-field select {
    padding: 0.375rem;
    border: 2px solid #e5e7eb;
    border-radius: 8px;
    font-size: 0.875rem;
    background: white;
    transition: all 0.2s ease;
}

.form-field select:focus {
    outline: none;
    border-color: #667eea;
    box-shadow: 0 0 0 3px rgba(102, 126, 234, 0.1);
}

.list-item.key-value {
    display: grid;
    grid-template-columns: 1fr 1fr auto;
    gap: 0.5rem;
    align-items: center;
}

.list-item.url-rewrite-item {
    display: flex;
    flex-direction: column;
    align-items: stretch;
    gap: 0.5rem;
}

.rewrite-row {
    display: grid;
    grid-template-columns: 1fr 1fr auto;
    gap: 0.75rem;
    align-items: end;
}

.rewrite-field {
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
    flex: 1;
    min-width: 0;
}

.rewrite-remove-button {
    margin-bottom: 0.15rem;
}

.inline-checkbox {
    gap: 0.5rem;
    margin: 0;
    display: flex !important;
    align-self: flex-start;
    margin: 0.5rem 0;
}

.inline-checkbox input[type='checkbox'] {
    margin: 0;
}

@media (max-width: 640px) {
    .rewrite-row {
        grid-template-columns: 1fr;
    }

    .rewrite-remove-button {
        justify-self: end;
        margin-bottom: 0;
    }
}

.rewrite-label {
    font-size: 0.75rem;
    font-weight: 600;
    color: #4b5563;
    margin: 0;
    padding: 0;
}

.key-input,
.value-input {
    padding: 0.45rem;
    border: 2px solid #e5e7eb;
    border-radius: 6px;
    font-size: 0.875rem;
    background: white;
    transition: all 0.2s ease;
}

.key-input:focus,
.value-input:focus {
    outline: none;
    border-color: #667eea;
    box-shadow: 0 0 0 3px rgba(102, 126, 234, 0.1);
}

.handler-info {
    margin-top: 0.75rem;
    padding: 0.75rem;
    background: #f0f9ff;
    border: 1px solid #bae6fd;
    border-radius: 6px;
    color: #0c4a6e;
    font-size: 0.875rem;
}

.handler-info p {
    margin: 0;
}

.handler-info strong {
    color: #0369a1;
}

/* Request Handler Two Column Layout */
.handler-two-column-layout {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 2rem;
    padding: 1rem 1.25rem;
    background: white;
}

.handler-column {
    display: flex;
    flex-direction: column;
    gap: 1.5rem;
}

.handler-column .form-field {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
}

.handler-column .form-field label {
    font-weight: 600;
    color: #374151;
    font-size: 0.875rem;
    margin-bottom: 0.25rem;
}

.handler-column .form-field input,
.handler-column .form-field select {
    padding: 0.375rem;
    border: 2px solid #e5e7eb;
    border-radius: 8px;
    font-size: 0.875rem;
    transition: all 0.2s ease;
    background: white;
}

.handler-column .form-field input:focus,
.handler-column .form-field select:focus {
    outline: none;
    border-color: #667eea;
    box-shadow: 0 0 0 3px rgba(102, 126, 234, 0.1);
}

@media (max-width: 1024px) {
    .handler-two-column-layout {
        grid-template-columns: 1fr;
        gap: 1rem;
    }
}

/* Modal Styles */
.modal-overlay {
    position: fixed;
    top: 0;
    left: 0;
    right: 0;
    bottom: 0;
    background: rgba(0, 0, 0, 0.6);
    backdrop-filter: blur(4px);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 1000;
    animation: modalFadeIn 0.2s ease;
}

.modal-content {
    background: white;
    border-radius: 12px;
    max-width: 500px;
    width: 90%;
    max-height: 80vh;
    overflow-y: auto;
    box-shadow: 0 20px 40px rgba(0, 0, 0, 0.15);
    border: 1px solid #e5e7eb;
    animation: modalSlideIn 0.3s ease;
}

.modal-header {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 1.5rem;
    border-bottom: 1px solid #f1f5f9;
    background: linear-gradient(135deg, #fef3c7 0%, #fed7aa 100%);
    border-radius: 12px 12px 0 0;
}

.modal-header h3 {
    margin: 0;
    color: #92400e;
    font-size: 1.25rem;
    font-weight: 700;
    display: flex;
    align-items: center;
    gap: 0.5rem;
}

.modal-close-button {
    background: none;
    border: none;
    font-size: 1.5rem;
    color: #6b7280;
    cursor: pointer;
    padding: 0.25rem;
    border-radius: 4px;
    transition: all 0.2s ease;
    width: 32px;
    height: 32px;
    display: flex;
    align-items: center;
    justify-content: center;
}

.modal-close-button:hover {
    background: rgba(0, 0, 0, 0.1);
    color: #374151;
}

.modal-body {
    padding: 1.5rem;
}

.modal-warning {
    display: flex;
    gap: 1rem;
    align-items: flex-start;
}

.modal-error {
    display: flex;
    gap: 1rem;
    align-items: flex-start;
}

.warning-icon {
    font-size: 1.5rem;
    flex-shrink: 0;
    margin-top: 0.25rem;
}

.error-icon {
    font-size: 1.5rem;
    flex-shrink: 0;
    margin-top: 0.25rem;
}

.modal-warning strong,
.modal-error strong {
    color: #1f2937;
    font-size: 1.1rem;
    margin-bottom: 0.5rem;
    display: block;
}

.modal-warning p,
.modal-error p {
    color: #4b5563;
    margin: 0.5rem 0;
    line-height: 1.5;
}

.modal-warning ul {
    color: #4b5563;
    margin: 0.5rem 0;
    padding-left: 1.25rem;
    line-height: 1.6;
}

.modal-warning li {
    margin-bottom: 0.25rem;
}

.warning-note {
    background: #fef3c7;
    border: 1px solid #f59e0b;
    border-radius: 6px;
    padding: 0.75rem;
    margin-top: 1rem;
    color: #92400e !important;
    font-weight: 500;
    font-size: 0.875rem;
}

.modal-footer {
    padding: 1rem 1.5rem;
    border-top: 1px solid #f1f5f9;
    background: #f8fafc;
    border-radius: 0 0 12px 12px;
}

.modal-actions,
.modal-actions-error {
    display: flex;
    gap: 0.75rem;
    justify-content: flex-end;
}

.modal-button {
    padding: 0.75rem 1.5rem;
    border: none;
    border-radius: 8px;
    font-weight: 600;
    cursor: pointer;
    transition: all 0.2s ease;
    font-size: 0.875rem;
}

.modal-button.secondary {
    background: #f3f4f6;
    color: #374151;
    border: 1px solid #d1d5db;
}

.modal-button.secondary:hover {
    background: #e5e7eb;
    transform: translateY(-1px);
}

.modal-button.danger {
    background: linear-gradient(135deg, #ef4444, #dc2626);
    color: white;
    box-shadow: 0 2px 4px rgba(239, 68, 68, 0.2);
}

.modal-button.danger:not(:disabled):hover {
    transform: translateY(-1px);
    box-shadow: 0 4px 12px rgba(239, 68, 68, 0.3);
}

.modal-button:disabled {
    background: #9ca3af;
    color: #6b7280;
    cursor: not-allowed;
    box-shadow: none;
}

.modal-button:disabled:hover {
    transform: none;
    box-shadow: none;
}

@keyframes modalFadeIn {
    from {
        opacity: 0;
    }
    to {
        opacity: 1;
    }
}

@keyframes modalSlideIn {
    from {
        opacity: 0;
        transform: translateY(-20px) scale(0.95);
    }
    to {
        opacity: 1;
        transform: translateY(0) scale(1);
    }
}

@media (max-width: 768px) {
    .modal-content {
        width: 95%;
        margin: 1rem;
    }

    .modal-actions,
    .modal-actions-error {
        flex-direction: column;
    }

    .modal-button {
        width: 100%;
    }
}
</style>
