<script setup>
import { ref, reactive, computed, onMounted, onUnmounted, watch } from 'vue';
import { apiFetch } from '../api';
import LogViewer from './LogViewer.vue';
import ConfigurationEditor from './ConfigurationEditor.vue';
import OperationModeSelector from './OperationModeSelector.vue';
import UserProfile from './UserProfile.vue';

// Define props and emits
const props = defineProps({
    user: {
        type: Object,
        required: true,
    },
});

const emit = defineEmits(['logout']);

// Dashboard state
const activeView = ref('server-status');
const refreshRateStorageKey = 'gruxi_server_status_refresh_rate';
const refreshRateOptions = [
    { value: 1, label: '1 sec' },
    { value: 5, label: '5 sec' },
    { value: 15, label: '15 sec' },
    { value: 0, label: 'Paused' },
];
const defaultRefreshRate = 5;
const refreshRate = ref(defaultRefreshRate); // Default 5 seconds
let statsInterval = null;
let healthInterval = null;
let basicDataInterval = null;
const isRefreshing = ref(false);

// Menu items
const menuItems = [
    { id: 'server-status', name: 'Server Status' },
    { id: 'configuration', name: 'Configuration' },
    { id: 'logs', name: 'Logs' },
];

// Server stats (real data from monitoring endpoint)
const stats = reactive({
    serverStatus: null, // null = unknown, true = healthy, false = unhealthy
    uptime: '...',
    requests: 0,
    requestsPerSec: 0,
    activeConnections: null,
    maxConnections: null,
    memoryUsage: 0,
    listeners: [],
    sites: [],
    lastUpdated: new Date(),
});

// Basic server info (from /basic endpoint)
const basicData = reactive({
    gruxiVersion: '...',
    appPaths: null,
    versionCheck: null,
});

// Handle logout
const handleLogout = () => {
    emit('logout');
};

const compareListeners = (left, right) =>
    left.ip.localeCompare(right.ip, undefined, { numeric: true, sensitivity: 'base' }) ||
    left.port - right.port ||
    left.protocol.localeCompare(right.protocol);

const formatConnectionUsage = (active, limit) => {
    if (active == null) return '—';
    return limit == null ? String(active) : `${active} / ${limit}`;
};

const formatListenerAddress = (listener) => {
    const ip = listener.ip.includes(':') ? `[${listener.ip}]` : listener.ip;
    return `${ip}:${listener.port}`;
};

// Navigation
const setActiveView = (viewId) => {
    activeView.value = viewId;
};

// Function to fetch basic data from API
const updateBasicData = async () => {
    try {
        const response = await apiFetch('/basic', {
            method: 'GET',
        });

        if (response.ok) {
            const data = await response.json();
            basicData.gruxiVersion = data.gruxi_version || '...';
            basicData.appPaths = data.app_paths || null;
            basicData.versionCheck = data.version_check || null;
            props.user.username = data.username || props.user.username;
        } else if (response.status === 401) {
            emit('logout');
        } else {
            console.error('Failed to fetch basic data:', response.status);
        }
    } catch (error) {
        console.error('Error fetching basic data:', error);
    }
};

// Function to fetch real monitoring data from API
const updateStats = async () => {
    // First check if server is healthy
    if (stats.serverStatus === null) {
        await checkHealth();
    }

    if (stats.serverStatus !== true) {
        return;
    }

    try {
        const response = await apiFetch('/monitoring', {
            method: 'GET',
        });

        if (response.ok) {
            const data = await response.json();

            // Update stats with real monitoring data
            stats.requests = data.requests_served || 0;
            stats.requestsPerSec = data.requests_per_sec || 0;
            stats.activeConnections = data.active_connections ?? null;
            stats.maxConnections = data.max_connections ?? null;
            stats.memoryUsage = data.memory_usage || 0;
            stats.totalMemory = data.total_memory || 0;
            stats.cpuUsage = data.cpu_usage || 0;
            stats.selfUsedMemory = data.self_used_memory || 0;
            stats.listeners = Object.entries(data.binding_states || {}).map(([id, binding]) => ({
                id,
                ip: binding.ip,
                port: binding.port,
                protocol: String(binding.protocol || '').toUpperCase(),
                activeConnections: binding.active_connections ?? null,
                maxConnections: binding.max_connections ?? null,
                requests: binding.requests_served || 0,
                requestsPerSec: binding.requests_per_sec || 0,
                uptime: binding.uptime_seconds || 0,
            })).sort(compareListeners);
            stats.sites = Object.entries(data.site_states || {}).map(([id, site]) => ({
                id,
                hostnames: Array.isArray(site.hostnames) && site.hostnames.length ? site.hostnames.join(', ') : '*',
                requests: site.requests_served || 0,
                requestsPerSec: site.requests_per_sec || 0,
                uptime: site.uptime_seconds || 0,
                fileCache: site.file_cache || {},
                tls: site.tls,
            }));

            // Convert uptime seconds to human readable format
            const uptimeSeconds = data.uptime_seconds || 0;
            stats.uptime = formatDuration(uptimeSeconds);

            stats.lastUpdated = new Date();
        } else if (response.status === 401) {
            // Session expired, redirect to login
            emit('logout');
        } else {
            console.error('Failed to fetch monitoring data:', response.status);
        }
    } catch (error) {
        console.error('Error fetching monitoring data:', error);
    }
};

// Function to check server health using the healthcheck endpoint
const checkHealth = async () => {
    try {
        const response = await apiFetch('/healthcheck', {
            method: 'GET',
        });

        if (response.ok) {
            stats.serverStatus = true;
            return true; // Server is healthy
        }
        stats.serverStatus = false;
        return false; // Server is not healthy
    } catch (error) {
        console.error('Health check failed:', error);
        stats.serverStatus = false;
        return false; // Server is not reachable
    }
};

// Format last updated time in local time format
const lastUpdatedFormatted = computed(() => {
    return stats.lastUpdated.toLocaleTimeString([], {
        hour: '2-digit',
        minute: '2-digit',
        second: '2-digit',
    });
});

// Start/restart stats update interval
const startStatsInterval = () => {
    if (statsInterval) {
        clearInterval(statsInterval);
    }
    if (refreshRate.value > 0) {
        statsInterval = setInterval(updateStats, refreshRate.value * 1000);
    }
};

const refreshStats = async () => {
    if (isRefreshing.value) {
        return;
    }
    isRefreshing.value = true;
    try {
        await checkHealth();
        await updateStats();
    } finally {
        isRefreshing.value = false;
    }
};

const tlsDetails = ({ error, expires_at }) => {
    const expiry = expires_at == null ? null : new Date(expires_at * 1000).toLocaleString();
    return [error, expiry && `Certificate expires ${expiry}`].filter(Boolean).join('\n') || 'TLS certificate is valid';
};

const formatDuration = (seconds) => {
    const days = Math.floor(seconds / 86400);
    const hours = Math.floor((seconds % 86400) / 3600);
    const minutes = Math.floor((seconds % 3600) / 60);
    const remainingSeconds = seconds % 60;
    if (days > 0) return `${days}d ${hours}h`;
    if (hours > 0) return `${hours}h ${minutes}m`;
    if (minutes > 0) return `${minutes}m ${remainingSeconds}s`;
    return `${remainingSeconds}s`;
};

// Format data, like memory usage etc
const formatDataSize = (count) => {
    // If count is undefined or null, return 'N/A'
    if (count == null) {
        return 'N/A';
    }

    if (count >= 1000000000) {
        return (count / 1000000000).toFixed(2) + ' GB';
    } else if (count >= 1000000) {
        return (count / 1000000).toFixed(2) + ' MB';
    } else if (count >= 1000) {
        return (count / 1000).toFixed(0) + ' KB';
    } else {
        return count.toString();
    }
};

// Format full request counts with grouping separators
const formatRequestCount = (count) => {
    return Number(count).toLocaleString();
};

const normalizeRefreshRate = (value) => {
    const parsed = Number.parseInt(value, 10);
    const allowedValues = refreshRateOptions.map((option) => option.value);
    if (Number.isNaN(parsed) || !allowedValues.includes(parsed)) {
        return defaultRefreshRate;
    }
    return parsed;
};

const loadStoredRefreshRate = () => {
    try {
        const storedValue = sessionStorage.getItem(refreshRateStorageKey);
        if (!storedValue) {
            return defaultRefreshRate;
        }
        return normalizeRefreshRate(storedValue);
    } catch (error) {
        console.error('Failed to load refresh rate from session storage:', error);
        return defaultRefreshRate;
    }
};

const saveRefreshRate = (value) => {
    try {
        sessionStorage.setItem(refreshRateStorageKey, String(value));
    } catch (error) {
        console.error('Failed to save refresh rate to session storage:', error);
    }
};

// Watch for refresh rate changes
watch(refreshRate, (value) => {
    saveRefreshRate(value);
    startStatsInterval();
});

// Initialize dashboard
onMounted(() => {
    refreshRate.value = loadStoredRefreshRate();
    updateBasicData();
    basicDataInterval = setInterval(updateBasicData, 5 * 60 * 1000);
    refreshStats();
    startStatsInterval();
    healthInterval = setInterval(checkHealth, 5 * 1000);
});

// Cleanup on unmount
onUnmounted(() => {
    if (statsInterval) {
        clearInterval(statsInterval);
    }
    if (healthInterval) {
        clearInterval(healthInterval);
    }
    if (basicDataInterval) {
        clearInterval(basicDataInterval);
    }
});
</script>

<template>
    <div class="admin-layout">
        <!-- Left Sidebar -->
        <aside class="sidebar">
            <div class="sidebar-header">
                <div class="logo">
                    <span class="logo-icon"
                        ><svg xmlns="http://www.w3.org/2000/svg" fill="none" viewBox="39 55 146 146">
                            <defs>
                                <linearGradient id="a" x1="48" y1="48" x2="208" y2="208" gradientUnits="userSpaceOnUse">
                                    <stop offset="0%" stop-color="#7C3AED" />
                                    <stop offset="100%" stop-color="#06B6D4" />
                                </linearGradient>
                            </defs>
                            <path d="M176 64H80l-32 64 32 64h96v-64h-48" stroke="url(#a)" stroke-width="18" stroke-linecap="round" stroke-linejoin="round" /></svg
                    ></span>
                    <span class="logo-text">Gruxi admin</span>
                </div>
            </div>

            <nav class="sidebar-nav" aria-label="Primary">
                <ul class="nav-list">
                    <li v-for="item in menuItems" :key="item.id" class="nav-item">
                        <button :class="['nav-link', { active: activeView === item.id }]" @click="setActiveView(item.id)">
                            <span class="nav-icon" aria-hidden="true">{{ item.id === 'server-status' ? '◉' : item.id === 'configuration' ? '⚙' : '▤' }}</span>
                            <span class="nav-text">{{ item.name }}</span>
                            <span v-if="item.id === 'server-status'" :class="['menu-status-indicator', stats.serverStatus === true ? 'online' : stats.serverStatus === false ? 'offline' : 'unknown']">
                                {{ stats.serverStatus ? 'Online' : stats.serverStatus === false ? 'Offline' : 'Checking' }}
                            </span>
                        </button>
                    </li>
                </ul>
            </nav>

            <div :class="['gruxi-version', { 'has-update': basicData.versionCheck?.should_update }]">
                Gruxi version: {{ basicData.gruxiVersion }}
                <a v-if="basicData.versionCheck?.should_update" class="update-badge" href="https://github.com/DaevTech/Gruxi/releases/latest" target="_blank" rel="noopener noreferrer">
                    {{ basicData.versionCheck.latest_version ? `v${basicData.versionCheck.latest_version} available` : 'Update available' }}
                </a>
            </div>
            <div class="sidebar-footer">
                <!-- Operation Mode Selector -->
                <OperationModeSelector :user="user" />

                <div class="footer-separator"></div>

                <div class="user-info" @click="setActiveView('user-profile')" role="button" tabindex="0" @keydown.enter="setActiveView('user-profile')">
                    <div class="user-avatar">👤</div>
                    <div class="user-details">
                        <div class="user-name">{{ user.username }}</div>
                        <div class="user-role">Administrator</div>
                    </div>
                </div>
            </div>
        </aside>

        <!-- Main Content Area -->
        <div class="main-content">
            <!-- Top Header -->
            <header class="top-header">
                <div class="header-left">
                    <h1 class="page-title">
                        {{ activeView === 'user-profile' ? 'User Profile' : menuItems.find((item) => item.id === activeView)?.name || 'Overview' }}
                    </h1>
                    <div v-if="activeView === 'server-status'" class="header-status-info">
                        <span class="last-updated">Last updated: {{ lastUpdatedFormatted }}</span>
                        <div class="refresh-rate-selector">
                            <label for="refresh-rate">Refresh:</label>
                            <select id="refresh-rate" v-model="refreshRate">
                                <option v-for="option in refreshRateOptions" :key="option.value" :value="option.value">
                                    {{ option.label }}
                                </option>
                            </select>
                        </div>
                        <button class="manual-refresh-btn" type="button" aria-label="Refresh status now" :disabled="isRefreshing" @click="refreshStats">
                            <span :class="{ spinning: isRefreshing }" aria-hidden="true">↻</span>
                        </button>
                    </div>
                </div>
                <div class="header-right">
                    <button @click="handleLogout" class="logout-btn">
                        <span class="logout-text">Logout</span>
                    </button>
                </div>
            </header>

            <!-- Content Area -->
            <main class="content-area">
                <section v-if="basicData.versionCheck?.critical_message" class="version-notice critical-notice" role="alert">
                    <h2>Critical notice</h2>
                    <p>{{ basicData.versionCheck.critical_message }}</p>
                </section>
                <section v-if="basicData.versionCheck?.message" class="version-notice important-notice" aria-label="Important notice">
                    <h2>Notice</h2>
                    <p>{{ basicData.versionCheck.message }}</p>
                </section>
                <!-- Server Status -->
                <div v-if="activeView === 'server-status'" class="view-content server-status-view">
                    <section class="server-kpis" aria-label="Global server metrics">
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>Server Status</h2><span class="status-dot" :class="stats.serverStatus ? 'online' : stats.serverStatus === false ? 'offline' : 'unknown'" aria-hidden="true"></span></div>
                            <p class="kpi-value" :class="stats.serverStatus ? 'good' : stats.serverStatus === false ? 'bad' : ''">{{ stats.serverStatus === true ? 'Up' : stats.serverStatus === false ? 'Down' : 'Unknown' }}</p>
                        </article>
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>Uptime</h2><span class="kpi-icon" aria-hidden="true">◷</span></div>
                            <p class="kpi-value">{{ stats.uptime }}</p>
                        </article>
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>Requests Served</h2><span class="kpi-icon" aria-hidden="true">⇄</span></div>
                            <p class="kpi-value">{{ formatRequestCount(stats.requests) }}</p>
                        </article>
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>Requests / Sec</h2><span class="kpi-icon" aria-hidden="true">⚡</span></div>
                            <p class="kpi-value">{{ stats.requestsPerSec }}</p>
                        </article>
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>Active Conns</h2><span class="kpi-icon" aria-hidden="true">⇌</span></div>
                            <p class="kpi-value connection-usage">{{ formatConnectionUsage(stats.activeConnections, stats.maxConnections) }}</p>
                        </article>
                    </section>

                    <section class="server-kpis" aria-label="Global server metrics">
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>System CPU Usage</h2><span class="kpi-icon" aria-hidden="true">◉</span></div>
                            <p class="kpi-value">{{ stats.cpuUsage }}%</p>
                        </article>
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>System Total Memory</h2><span class="kpi-icon" aria-hidden="true">▤</span></div>
                            <p class="kpi-value">{{ formatDataSize(stats.totalMemory) }}</p>
                        </article>
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>System Memory Usage</h2><span class="kpi-icon" aria-hidden="true">▥</span></div>
                            <p class="kpi-value">{{ formatDataSize(stats.memoryUsage) }}</p>
                        </article>
                        <article class="server-kpi-card">
                            <div class="kpi-heading"><h2>Gruxi Used Memory</h2><span class="kpi-icon" aria-hidden="true">▥</span></div>
                            <p class="kpi-value">{{ formatDataSize(stats.selfUsedMemory) }}</p>
                        </article>
                    </section>

                    <section class="status-section" aria-labelledby="listeners-heading">
                        <div class="section-heading">
                            <h2 id="listeners-heading">Listeners</h2>
                            <span class="section-count">{{ stats.listeners.length }}</span>
                        </div>
                        <div v-if="stats.listeners.length" class="listener-grid">
                            <article v-for="listener in stats.listeners" :key="listener.id" class="listener-card">
                                <div class="listener-title">
                                    <div class="listener-endpoint">
                                        <span class="listener-address">{{ formatListenerAddress(listener) }}</span>
                                        <span class="listener-protocol">{{ listener.protocol }}</span>
                                    </div>
                                    <span class="listener-state" :class="stats.serverStatus === true ? 'online' : stats.serverStatus === false ? 'offline' : 'unknown'">{{ stats.serverStatus === true ? 'Active' : stats.serverStatus === false ? 'Offline' : 'Checking' }}</span>
                                </div>
                                <div class="listener-metrics">
                                    <div><h3>Req / sec</h3><p>{{ listener.requestsPerSec }}</p></div>
                                    <div><h3>Served</h3><p>{{ formatRequestCount(listener.requests) }}</p></div>
                                    <div><h3>Uptime</h3><p>{{ formatDuration(listener.uptime) }}</p></div>
                                    <div><h3>Active Conns</h3><p class="connection-usage">{{ formatConnectionUsage(listener.activeConnections, listener.maxConnections) }}</p></div>
                                </div>
                            </article>
                        </div>
                        <p v-else class="empty-state">No listeners are configured.</p>
                    </section>

                    <section class="status-section" aria-labelledby="sites-heading">
                        <div class="section-heading">
                            <h2 id="sites-heading">Sites</h2>
                            <span class="section-count">{{ stats.sites.length }}</span>
                        </div>
                        <div class="sites-table-wrap">
                            <table class="sites-table">
                                <thead>
                                    <tr>
                                        <th scope="col">Hostnames</th>
                                        <th scope="col">TLS</th>
                                        <th scope="col" class="numeric-cell">Req / Sec</th>
                                        <th scope="col" class="numeric-cell">Served</th>
                                        <th scope="col">File Cache</th>
                                        <th scope="col">Not-Found Cache</th>
                                        <th scope="col" class="numeric-cell">Uptime</th>
                                    </tr>
                                </thead>
                                <tbody>
                                    <tr v-for="site in stats.sites" :key="site.id">
                                        <td class="hostname-cell">{{ site.hostnames }}</td>
                                        <td>
                                            <details v-if="site.tls" class="tls-status">
                                                <summary class="tls-badge" :class="{ 'tls-error': site.tls.error }" :title="tlsDetails(site.tls)">
                                                    {{ site.tls.error ? 'TLS ERROR' : 'TLS OK' }}
                                                </summary>
                                                <div class="tls-details">{{ tlsDetails(site.tls) }}</div>
                                            </details>
                                            <span v-else aria-label="TLS status unavailable">—</span>
                                        </td>
                                        <td class="numeric-cell">{{ site.requestsPerSec }}</td>
                                        <td class="numeric-cell" :class="{ 'primary-value': site.requests > 0 }">{{ formatRequestCount(site.requests) }}</td>
                                        <td><span class="cache-state" :class="{ enabled: site.fileCache.enabled }">{{ site.fileCache.enabled ? `${site.fileCache.current_items} / ${site.fileCache.max_items}` : 'Disabled' }}</span></td>
                                        <td><span class="cache-state" :class="{ enabled: site.fileCache.enabled }">{{ site.fileCache.enabled ? `${site.fileCache.not_found_cache_items} / ${site.fileCache.not_found_cache_max_items}` : 'Disabled' }}</span></td>
                                        <td class="numeric-cell">{{ formatDuration(site.uptime) }}</td>
                                    </tr>
                                    <tr v-if="!stats.sites.length">
                                        <td colspan="7" class="empty-table-cell">No sites are configured.</td>
                                    </tr>
                                </tbody>
                            </table>
                        </div>
                    </section>
                </div>

                <!-- Logs View -->
                <div v-else-if="activeView === 'logs'" class="view-content">
                    <LogViewer :user="user" />
                </div>

                <!-- Configuration View -->
                <div v-else-if="activeView === 'configuration'" class="view-content">
                    <ConfigurationEditor :user="user" :inline="true" :appPaths="basicData.appPaths" />
                </div>

                <!-- User Profile View -->
                <div v-else-if="activeView === 'user-profile'" class="view-content">
                    <UserProfile :user="user" @logout="handleLogout" />
                </div>

                <!-- Other Views -->
                <div v-else class="view-content">
                    <div class="placeholder-content">
                        <div class="placeholder-icon">{{ menuItems.find((item) => item.id === activeView)?.icon || '�' }}</div>
                        <h2>{{ menuItems.find((item) => item.id === activeView)?.name || 'Page' }}</h2>
                        <p>This section is under development and will be implemented in future updates.</p>
                    </div>
                </div>
            </main>
        </div>
    </div>
</template>

<style scoped>
.admin-layout {
    display: flex;
    width: 100%;
    height: 100vh;
    min-height: 600px;
    overflow: hidden;
    background: #f4f6fa;
    color: #191b23;
    font-family: 'Instrument Sans', -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
}

.sidebar {
    display: flex;
    flex: 0 0 240px;
    flex-direction: column;
    background: #151e2c;
    border-right: 1px solid #263348;
    color: #f1f5f9;
}

.sidebar-header {
    display: flex;
    min-height: 72px;
    align-items: center;
    padding: 1rem 1.25rem;
    border-bottom: 1px solid #263348;
}

.logo {
    display: flex;
    align-items: center;
    gap: 0.65rem;
}

.logo-icon {
    display: grid;
    width: 32px;
    height: 32px;
    flex: 0 0 32px;
    place-items: center;
    border-radius: 6px;
}

.logo-icon svg {
    width: 25px;
    height: 25px;
}

.logo-text {
    color: #f1f5f9;
    font-size: 0.95rem;
    font-weight: 700;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    white-space: nowrap;
}

.sidebar-nav {
    flex: 1;
    padding: 0.75rem 0.5rem;
}

.nav-list {
    margin: 0;
    padding: 0;
    list-style: none;
}

.nav-item {
    margin-bottom: 0.25rem;
}

.nav-link {
    display: flex;
    width: 100%;
    min-height: 42px;
    align-items: center;
    gap: 0.65rem;
    padding: 0.6rem 0.75rem;
    border: 0;
    border-radius: 7px;
    background: transparent;
    color: #94a3b8;
    cursor: pointer;
    text-align: left;
    transition: background-color 120ms ease-out, color 120ms ease-out;
}

.nav-link:hover {
    background: #1e293b;
    color: #f1f5f9;
}

.nav-link.active {
    background: #2563eb;
    color: #fff;
}

.nav-icon {
    width: 18px;
    flex: 0 0 18px;
    font-size: 1rem;
    text-align: center;
}

.nav-text {
    display: flex;
    width: 100%;
    align-items: center;
    font-size: 0.875rem;
    font-weight: 500;
    white-space: nowrap;
}

.menu-status-indicator {
    display: inline-flex;
    margin-left: auto;
    padding: 0.15rem 0.45rem;
    border-radius: 999px;
    background: #d1fae5;
    color: #065f46;
    font-size: 0.65rem;
    font-weight: 700;
}

.menu-status-indicator.offline {
    background: #fee2e2;
    color: #991b1b;
}

.menu-status-indicator.unknown {
    background: #e7e7f3;
    color: #434655;
}

.gruxi-version {
    margin: 0 0 0.75rem;
    padding: 0 1rem;
    color: #94a3b8;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 0.75rem;
}

.update-badge {
    display: inline-block;
    margin-top: 0.4rem;
    padding: 0.2rem 0.4rem;
    border-radius: 4px;
    background: #92400e;
    color: #fff;
    font-family: 'Instrument Sans', -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
    font-weight: 700;
    text-decoration: none;
}

.update-badge:hover,
.update-badge:focus-visible {
    text-decoration: underline;
}

.version-notice {
    margin-bottom: 1rem;
    padding: 1rem;
    border: 1px solid;
    border-radius: 8px;
    overflow-wrap: anywhere;
}

.version-notice h2 {
    margin: 0 0 0.4rem;
    font-size: 1rem;
}

.version-notice p {
    margin: 0;
    white-space: pre-wrap;
}

.critical-notice {
    border-color: #b91c1c;
    background: #fee2e2;
    color: #7f1d1d;
}

.important-notice {
    border-color: #d97706;
    background: #fffbeb;
    color: #78350f;
}

.sidebar-footer {
    padding: 1rem;
    border-top: 1px solid #263348;
}

.footer-separator {
    height: 1px;
    margin: 1rem -1rem;
    background: #263348;
}

.user-info {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    padding: 0.35rem;
    border-radius: 8px;
    cursor: pointer;
}

.user-info:hover {
    background: #1e293b;
}

.user-avatar {
    display: grid;
    width: 34px;
    height: 34px;
    flex: 0 0 34px;
    place-items: center;
    border-radius: 50%;
    background: #2563eb;
    font-size: 1rem;
}

.user-details {
    min-width: 0;
}

.user-name,
.user-role {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}

.user-name {
    color: #fff;
    font-size: 0.875rem;
    font-weight: 600;
}

.user-role {
    color: #94a3b8;
    font-size: 0.75rem;
}

.main-content {
    display: flex;
    min-width: 0;
    flex: 1;
    flex-direction: column;
    overflow: hidden;
    background: #f4f6fa;
}

.top-header {
    display: flex;
    min-height: 68px;
    align-items: center;
    justify-content: space-between;
    gap: 1rem;
    padding: 0.8rem 1.5rem;
    border-bottom: 1px solid #cbd5e1;
    background: #fff;
}

.header-left,
.header-status-info,
.refresh-rate-selector,
.header-right {
    display: flex;
    align-items: center;
}

.header-left {
    flex-wrap: wrap;
    gap: 1rem;
}

.page-title {
    margin: 0;
    color: #191b23;
    font-size: 1.5rem;
    font-weight: 700;
    letter-spacing: -0.02em;
}

.header-status-info {
    flex-wrap: wrap;
    gap: 0.75rem;
    color: #5b6270;
    font-size: 0.8rem;
}

.last-updated {
    color: #5b6270;
    white-space: nowrap;
}

.refresh-rate-selector {
    gap: 0.5rem;
}

.refresh-rate-selector label {
    color: #5b6270;
    font-weight: 500;
    white-space: nowrap;
}

.refresh-rate-selector select {
    width: auto;
    min-width: 96px;
    padding: 0.35rem 0.55rem;
    border: 1px solid #cbd5e1;
    border-radius: 6px;
    background: #fff;
    color: #191b23;
    font: inherit;
}

.manual-refresh-btn {
    display: inline-flex;
    width: 34px;
    height: 34px;
    min-height: 34px;
    align-items: center;
    justify-content: center;
    padding: 0;
    border: 1px solid #cbd5e1;
    border-radius: 7px;
    background: #fff;
    color: #434655;
    cursor: pointer;
    font-size: 1.25rem;
}

.manual-refresh-btn:hover:not(:disabled) {
    background: #f8fafc;
    color: #191b23;
}

.manual-refresh-btn:disabled {
    cursor: wait;
    opacity: 0.6;
}

.manual-refresh-btn .spinning {
    animation: status-refresh-spin 0.8s linear infinite;
}

.logout-btn {
    padding: 0.55rem 0.9rem;
    border: 0;
    border-radius: 7px;
    background: #dc2626;
    color: #fff;
    cursor: pointer;
    font-weight: 600;
}

.logout-btn:hover {
    background: #b91c1c;
}

.content-area {
    min-height: 0;
    flex: 1;
    overflow-y: auto;
    padding: 1.5rem;
}

.view-content {
    max-width: 1440px;
    margin: 0 auto;
}

.server-status-view {
    display: flex;
    width: 100%;
    flex-direction: column;
    gap: 1.75rem;
}

.server-kpis {
    display: grid;
    grid-template-columns: repeat(5, minmax(0, 1fr));
    gap: 1rem;
}

.server-kpi-card,
.listener-card,
.sites-table-wrap {
    border: 1px solid #cbd5e1;
    border-radius: 10px;
    background: #fff;
    box-shadow: 0 1px 3px rgba(15, 23, 42, 0.06);
}

.server-kpi-card {
    display: flex;
    min-width: 0;
    min-height: 112px;
    flex-direction: column;
    justify-content: space-between;
    gap: 0.6rem;
    padding: 1rem;
}

.kpi-heading,
.listener-title,
.section-heading {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 0.5rem;
}

.kpi-heading h2 {
    margin: 0;
    overflow: hidden;
    color: #5b6270;
    font-size: 0.68rem;
    font-weight: 700;
    letter-spacing: 0.08em;
    text-overflow: ellipsis;
    text-transform: uppercase;
    white-space: nowrap;
}

.status-dot {
    width: 10px;
    height: 10px;
    flex: 0 0 10px;
    border-radius: 50%;
    background: #94a3b8;
}

.status-dot.online {
    background: #059669;
}

.status-dot.offline {
    background: #dc2626;
}

.kpi-icon {
    color: #737686;
    font-size: 1.1rem;
    line-height: 1;
}

.kpi-value {
    margin: 0;
    overflow: hidden;
    color: #191b23;
    font-size: clamp(1.35rem, 2vw, 1.9rem);
    font-weight: 700;
    letter-spacing: -0.03em;
    text-overflow: ellipsis;
    white-space: nowrap;
}

.kpi-value.good {
    color: #059669;
}

.kpi-value.bad {
    color: #dc2626;
}

.status-section {
    display: flex;
    flex-direction: column;
    gap: 0.85rem;
}

.section-heading {
    justify-content: flex-start;
    gap: 0.6rem;
}

.section-heading h2 {
    margin: 0;
    color: #191b23;
    font-size: 1.125rem;
    font-weight: 700;
}

.section-count {
    min-width: 24px;
    padding: 0.15rem 0.4rem;
    border-radius: 999px;
    background: #dbe1ff;
    color: #182d63;
    font-size: 0.7rem;
    font-weight: 700;
    text-align: center;
}

.listener-grid {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 1rem;
}

.listener-card {
    display: flex;
    min-width: 0;
    flex-direction: column;
    gap: 1rem;
    padding: 1.1rem;
}

.listener-title {
    min-width: 0;
}

.listener-endpoint {
    display: flex;
    min-width: 0;
    align-items: center;
    gap: 0.55rem;
}

.listener-address {
    overflow-wrap: anywhere;
    color: #191b23;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 0.82rem;
    font-weight: 600;
}

.listener-protocol {
    display: inline-flex;
    flex: 0 0 auto;
    align-items: center;
    padding: 0.25rem 0.55rem;
    border-radius: 999px;
    background: #dbe1ff;
    color: #182d63;
    font-size: 0.68rem;
    font-weight: 700;
    letter-spacing: 0.04em;
}

.listener-state,
.cache-state {
    display: inline-flex;
    width: fit-content;
    flex: 0 0 auto;
    align-items: center;
    padding: 0.25rem 0.55rem;
    border-radius: 999px;
    background: #e7e7f3;
    color: #434655;
    font-size: 0.68rem;
    font-weight: 700;
    white-space: nowrap;
}

.listener-state.online,
.cache-state.enabled {
    background: #d1fae5;
    color: #065f46;
}

.listener-state.offline {
    background: #fee2e2;
    color: #991b1b;
}

.listener-metrics {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0.5rem;
    padding-top: 0.8rem;
    border-top: 1px solid #e2e8f0;
}

.listener-metrics h3 {
    margin: 0 0 0.25rem;
    color: #5b6270;
    font-size: 0.68rem;
    font-weight: 600;
}

.listener-metrics p {
    margin: 0;
    color: #191b23;
    font-size: 0.9rem;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
}

.kpi-value.connection-usage,
.listener-metrics .connection-usage {
    overflow-wrap: anywhere;
    white-space: normal;
}

.sites-table-wrap {
    width: 100%;
    overflow-x: auto;
}

.sites-table {
    width: 100%;
    min-width: 760px;
    border-collapse: collapse;
    text-align: left;
}

.sites-table th {
    padding: 0.8rem 1rem;
    border-bottom: 1px solid #cbd5e1;
    background: #f8fafc;
    color: #5b6270;
    font-size: 0.68rem;
    font-weight: 700;
    letter-spacing: 0.07em;
    text-transform: uppercase;
    white-space: nowrap;
}

.sites-table td {
    padding: 0.9rem 1rem;
    border-bottom: 1px solid #e2e8f0;
    color: #434655;
    font-size: 0.82rem;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
}

.sites-table tr:last-child td {
    border-bottom: 0;
}

.sites-table tbody tr:hover {
    background: #f8fafc;
}

.hostname-cell {
    max-width: 320px;
    overflow-wrap: anywhere;
    color: #191b23 !important;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-weight: 600;
    white-space: normal !important;
}

.tls-badge {
    display: inline-block;
    padding: 0.2rem 0.5rem;
    border-radius: 0.3rem;
    background: #e7f6ec;
    color: #155d35;
    font-weight: 700;
    cursor: pointer;
    white-space: nowrap;
}

.tls-badge.tls-error {
    background: #fcebeb;
    color: #a42525;
}

.tls-details {
    margin-top: 0.4rem;
    min-width: 12rem;
    max-width: 22rem;
    white-space: pre-line;
    overflow-wrap: anywhere;
}

.numeric-cell {
    text-align: right;
}

.sites-table .primary-value {
    color: #004ac6;
    font-weight: 700;
}

.empty-state,
.empty-table-cell {
    margin: 0;
    padding: 1.5rem;
    color: #737686;
    font-size: 0.875rem;
    text-align: center;
}

.placeholder-content {
    padding: 4rem 2rem;
    color: #6b7280;
    text-align: center;
}

.placeholder-content h2 {
    margin: 0 0 1rem;
    color: #374151;
    font-size: 1.5rem;
}

.placeholder-content p {
    max-width: 400px;
    margin: 0 auto;
    font-size: 1rem;
}

@keyframes status-refresh-spin {
    to {
        transform: rotate(360deg);
    }
}

@media (max-width: 1100px) {
    .server-kpis {
        grid-template-columns: repeat(3, minmax(0, 1fr));
    }

    .listener-grid {
        grid-template-columns: repeat(2, minmax(0, 1fr));
    }
}

@media (max-width: 768px) {
    .admin-layout {
        height: auto;
        min-height: 100vh;
        overflow: visible;
        flex-direction: column;
    }

    .sidebar {
        width: 100%;
        min-height: auto;
        flex: 0 0 auto;
    }

    .sidebar-nav {
        padding: 0.5rem;
    }

    .nav-list {
        display: flex;
        gap: 0.25rem;
        overflow-x: auto;
    }

    .nav-item {
        flex: 0 0 auto;
        margin: 0;
    }

    .nav-link {
        width: auto;
        padding: 0.55rem 0.7rem;
    }

    .gruxi-version:not(.has-update),
    .sidebar-footer {
        display: none;
    }

    .main-content {
        overflow: visible;
    }

    .top-header {
        align-items: flex-start;
        padding: 0.9rem 1rem;
    }

    .header-left {
        flex-direction: column;
        align-items: flex-start;
        gap: 0.5rem;
    }

    .header-status-info {
        font-size: 0.75rem;
    }

    .content-area {
        overflow: visible;
        padding: 1rem;
    }

    .server-kpis {
        grid-template-columns: repeat(2, minmax(0, 1fr));
        gap: 0.7rem;
    }

    .server-kpi-card {
        min-height: 100px;
        padding: 0.8rem;
    }

    .listener-grid {
        grid-template-columns: 1fr;
    }
}

@media (max-width: 520px) {
    .server-kpis {
        grid-template-columns: 1fr;
    }

    .top-header {
        flex-wrap: wrap;
    }

    .header-right {
        align-self: flex-start;
    }

    .listener-title {
        flex-wrap: wrap;
    }
}
</style>
