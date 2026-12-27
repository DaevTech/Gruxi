import { test } from 'node:test';
import assert from 'node:assert/strict';
import { coreApi, createResourceApi, createSiteBindingApi, loadEditorResources, saveEditorResources, saveResourceChanges } from './resourceApi.js';

const resource = (id, value = id) => ({ id, value });
const relation = (site_id, binding_id) => ({ site_id, binding_id });

test('editing a nested processor saves its owning site', async () => {
    const original = [{ id: 'site', request_handlers: [{ id: 'handler', processor: { type: 'static', config: { web_root: 'old' } } }] }];
    const draft = structuredClone(original);
    draft[0].request_handlers[0].processor.config.web_root = 'new';
    const updates = [];
    const api = { update: async (site) => { updates.push(site); return site; } };
    await saveResourceChanges(api, original, draft, () => {});
    assert.deepEqual(updates, draft);
});

test('editing one site cache saves only that site with its complete settings', async () => {
    const original = [
        { id: 'one', access_log_config: null, short_caches_config: {}, file_cache_config: { cache_item_size: 10, cache_max_size_per_file: 1024, max_item_lifetime: 60 }, http_caching_config: {} },
        { id: 'two', access_log_config: null, short_caches_config: null, file_cache_config: null, http_caching_config: null },
    ];
    const draft = structuredClone(original);
    draft[0].file_cache_config.cache_item_size = 50;
    draft[0].http_caching_config = null;
    draft[0].short_caches_config = null;
    draft[0].access_log_config = { file_path: 'one-access.log' };
    const updates = [];
    await saveResourceChanges({ update: async (site) => { updates.push(site); return site; } }, original, draft, () => {});
    assert.deepEqual(updates, [draft[0]]);
    assert.deepEqual(draft[1], original[1]);
});

test('adding, editing and removing site rate limits saves the owning site', async () => {
    let original = [{ id: 'one', rate_limit_config: null }, { id: 'two', rate_limit_config: null }];
    const updates = [];
    const api = { update: async (site) => { updates.push(structuredClone(site)); return site; } };

    for (const rateLimit of [
        { site_rate_limit: 0, ip_rate_limit: 0 },
        { site_rate_limit: 100, ip_rate_limit: 5 },
        null,
    ]) {
        const draft = structuredClone(original);
        draft[0].rate_limit_config = rateLimit;
        await saveResourceChanges(api, original, draft, () => {});
        assert.deepEqual(updates.at(-1), draft[0]);
        original = draft;
    }

    assert.equal(updates.length, 3);
});

test('editor loads resources without prefetching site relationships', async () => {
    const originalFetch = globalThis.fetch;
    const calls = [];
    globalThis.fetch = async (path, init) => {
        calls.push([path, init.method]);
        const responses = {
            '/api/core': { enabled: true },
            '/api/bindings': [resource('binding')],
            '/api/sites': [resource('site')],
            '/api/managed-systems': [resource('managed-system')],
        };
        assert.ok(Object.hasOwn(responses, path), `Unexpected request ${path}`);
        return { ok: true, json: async () => responses[path] };
    };
    try {
        const result = await loadEditorResources(createResourceApi('/api/bindings'), createResourceApi('/api/sites'), createResourceApi('/api/managed-systems'));
        assert.deepEqual(result.bindings, [resource('binding')]);
        assert.deepEqual(result.config.php_cgi_handlers, [resource('managed-system')]);
        assert.deepEqual(result.config.sites, [resource('site')]);
        assert.deepEqual(result.config.binding_sites, []);
        assert.deepEqual(result.config.core, { enabled: true });
        assert.deepEqual(calls, [
            ['/api/core', 'GET'], ['/api/bindings', 'GET'], ['/api/sites', 'GET'], ['/api/managed-systems', 'GET'],
        ]);
    } finally {
        globalThis.fetch = originalFetch;
    }
});

test('core updates use PUT and return the saved settings or report errors', async () => {
    const originalFetch = globalThis.fetch;
    const originalDocument = globalThis.document;
    globalThis.document = { cookie: '__Host-gruxi_admin_csrf=token' };
    globalThis.fetch = async (path, init) => {
        assert.equal(path, '/api/core');
        assert.equal(init.method, 'PUT');
        assert.equal(init.headers.get('X-CSRF-Token'), 'token');
        assert.deepEqual(JSON.parse(init.body), { enabled: false });
        return { ok: true, json: async () => ({ enabled: false }) };
    };
    try {
        assert.deepEqual(await coreApi.update({ enabled: false }), { enabled: false });
        globalThis.fetch = async () => ({ ok: false, status: 400, json: async () => ({ error: 'Invalid core settings' }) });
        await assert.rejects(coreApi.update({ enabled: false }), /Invalid core settings/);
    } finally {
        globalThis.fetch = originalFetch;
        globalThis.document = originalDocument;
    }
});

const fixture = () => {
    const calls = [];
    const state = {
        originalBindings: [resource('old-binding')],
        bindings: [resource('new-binding')],
        originalManagedSystems: [resource('old-system')],
        managedSystems: [resource('new-system')],
        originalSites: [resource('old-site')],
        sites: [resource('new-site')],
        originalRelationships: [relation('old-site', 'old-binding')],
        relationships: [relation('new-site', 'new-binding')],
    };
    const api = (type) => ({
        remove: async (id) => { calls.push(`${type}:remove:${id}`); },
        create: async (item) => { calls.push(`${type}:create:${item.id}`); return item; },
        update: async (item) => { calls.push(`${type}:update:${item.id}`); return item; },
    });
    const update = (field) => (operation, item) => {
        state[field] = state[field].filter((old) => old.id !== item.id);
        if (operation !== 'remove') state[field].push(item);
    };
    const args = () => ({
        bindingApi: api('binding'), managedSystemApi: api('managed-system'), siteApi: api('site'),
        relationshipApi: {
            detach: async (item) => { calls.push(`detach:${item.site_id}:${item.binding_id}`); },
            attach: async (item) => { calls.push(`attach:${item.site_id}:${item.binding_id}`); },
        },
        ...state,
        onBindingSaved: update('originalBindings'),
        onManagedSystemSaved: update('originalManagedSystems'),
        onSiteSaved: update('originalSites'),
        onRelationshipSaved: (operation, item) => {
            state.originalRelationships = state.originalRelationships.filter((old) => old.site_id !== item.site_id || old.binding_id !== item.binding_id);
            if (operation !== 'remove') state.originalRelationships.push(item);
        },
    });
    return { calls, state, args };
};

test('detaches before deleting resources and attaches after creating them', async () => {
    const f = fixture();
    await saveEditorResources(f.args());
    assert.deepEqual(f.calls, [
        'detach:old-site:old-binding', 'binding:remove:old-binding', 'binding:create:new-binding',
        'managed-system:remove:old-system', 'managed-system:create:new-system',
        'site:remove:old-site', 'site:create:new-site', 'attach:new-site:new-binding',
    ]);
    assert.deepEqual(f.state.originalRelationships, f.state.relationships);
    f.calls.length = 0;
    await saveEditorResources(f.args());
    assert.deepEqual(f.calls, []);
});

test('a failed association can be retried without repeating saved operations', async () => {
    const f = fixture();
    const first = f.args();
    first.relationshipApi.attach = async () => { throw new Error('attach failed'); };
    await assert.rejects(saveEditorResources(first), /attach failed/);
    assert.deepEqual(f.state.originalBindings, f.state.bindings);
    assert.deepEqual(f.state.originalManagedSystems, f.state.managedSystems);
    assert.deepEqual(f.state.originalSites, f.state.sites);
    assert.deepEqual(f.state.originalRelationships, []);
    f.calls.length = 0;
    await saveEditorResources(f.args());
    assert.deepEqual(f.calls, ['attach:new-site:new-binding']);
});

test('site binding API uses encoded paths and propagates errors', async () => {
    const originalFetch = globalThis.fetch;
    const originalDocument = globalThis.document;
    const calls = [];
    globalThis.document = { cookie: '__Host-gruxi_admin_csrf=token' };
    globalThis.fetch = async (path, init) => {
        calls.push([path, init.method, init.headers.get('X-CSRF-Token')]);
        return { ok: true, json: async () => init.method === 'GET' ? ['binding/1'] : {} };
    };
    try {
        const api = createSiteBindingApi();
        assert.deepEqual(await api.list('site/1'), [relation('site/1', 'binding/1')]);
        await api.attach(relation('site/1', 'binding/1'));
        await api.detach(relation('site/1', 'binding/1'));
        assert.deepEqual(calls, [
            ['/api/sites/site%2F1/bindings', 'GET', null],
            ['/api/sites/site%2F1/bindings/binding%2F1', 'PUT', 'token'],
            ['/api/sites/site%2F1/bindings/binding%2F1', 'DELETE', 'token'],
        ]);
        globalThis.fetch = async () => ({ ok: false, status: 404, json: async () => ({ error: 'Binding not found' }) });
        await assert.rejects(api.attach(relation('site', 'missing')), /Binding not found/);
    } finally {
        globalThis.fetch = originalFetch;
        globalThis.document = originalDocument;
    }
});
