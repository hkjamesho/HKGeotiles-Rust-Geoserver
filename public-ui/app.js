const $ = (selector) => document.querySelector(selector);
const base = window.location.origin;
let refreshTimer;

function number(value) {
  return new Intl.NumberFormat(undefined, { notation: Number(value) >= 1000000 ? "compact" : "standard", maximumFractionDigits: 1 }).format(Number(value || 0));
}

function bytes(value) {
  const size = Number(value || 0);
  if (!size) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB", "PB"];
  const index = Math.min(Math.floor(Math.log(size) / Math.log(1024)), units.length - 1);
  return `${(size / (1024 ** index)).toFixed(index > 1 ? 1 : 0)} ${units[index]}`;
}

function duration(seconds) {
  const value = Number(seconds || 0);
  const days = Math.floor(value / 86400);
  const hours = Math.floor((value % 86400) / 3600);
  const minutes = Math.floor((value % 3600) / 60);
  if (days) return `${days}d ${hours}h`;
  if (hours) return `${hours}h ${minutes}m`;
  return `${minutes}m`;
}

function escapeHtml(value) {
  return String(value ?? "").replace(/[&<>"']/g, (character) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#039;" })[character]);
}

async function json(path) {
  const response = await fetch(path, { headers: { Accept: "application/json" }, cache: "no-store" });
  if (!response.ok) throw new Error(`${response.status} ${response.statusText}`);
  return response.json();
}

function setConnectionCards(datasets) {
  const first = datasets[0];
  const connections = [
    ["WMTS capabilities", "QGIS / ArcGIS WMTS", `${base}/api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities`],
    ["WMS capabilities", "QGIS / ArcGIS WMS", `${base}/api/wms?SERVICE=WMS&REQUEST=GetCapabilities`],
    ["WFS capabilities", "OGC WFS 2.0", `${base}/api/wfs?SERVICE=WFS&REQUEST=GetCapabilities`],
    ["XYZ template", "QGIS XYZ / {z}/{x}/{y}.png", first?.xyzUrlPng || `${base}/api/tiles/dataset/{datasetId}/{z}/{x}/{y}.png`],
    ["Dataset catalogue", "JSON", `${base}/api/datasets/available`],
    [first ? `${first.id} TileJSON` : "TileJSON", "TileJSON 2.2", first?.tileJsonUrl || `${base}/api/mbtiles/tilejson/{datasetId}`],
  ];
  $("#connections").innerHTML = connections.map(([title, protocol, url]) => `
    <article class="connection">
      <div class="connection-top"><h3>${escapeHtml(title)}</h3><span class="protocol">${escapeHtml(protocol)}</span></div>
      <div class="connection-code"><button class="link-copy" type="button" data-copy="${escapeHtml(url)}">${escapeHtml(url)}</button><button class="copy-button" type="button" data-copy="${escapeHtml(url)}">Copy</button></div>
    </article>`).join("");
}

function renderDatasets(datasets) {
  $("#dataset-count").textContent = number(datasets.length);
  $("#datasets-list").classList.remove("loading-list");
  $("#datasets-list").innerHTML = datasets.length ? datasets.map((dataset) => {
    const segments = Array.isArray(dataset.segments) ? dataset.segments : [];
    const zoomMin = Math.min(...segments.map((segment) => segment.zoomMin ?? 30));
    const zoomMax = Math.max(...segments.map((segment) => segment.zoomMax ?? 0));
    return `<article class="dataset-row">
      <div class="dataset-title"><strong>${escapeHtml(dataset.nameEn || dataset.id)}</strong><code>${escapeHtml(dataset.id)}</code></div>
      <div class="dataset-meta"><span class="tag">${escapeHtml(dataset.format || "tiles")}</span><span class="tag">Z ${segments.length ? zoomMin : "-"}-${segments.length ? zoomMax : "-"}</span><span class="tag">${segments.length} segment${segments.length === 1 ? "" : "s"}</span></div>
      <div class="service-actions">
        <button class="copy-button" type="button" data-copy="${escapeHtml(dataset.xyzUrlPng || dataset.xyzUrl || "")}">XYZ</button>
        <button class="copy-button" type="button" data-copy="${escapeHtml(dataset.wmtsCapabilitiesUrl || "")}">WMTS</button>
        <button class="copy-button" type="button" data-copy="${escapeHtml(dataset.wmsCapabilitiesUrl || "")}">WMS</button>
      </div>
    </article>`;
  }).join("") : '<p class="empty-state">No public tile datasets are currently published.</p>';
}

function renderWfs(layers) {
  $("#wfs-count").textContent = number(layers.length);
  $("#wfs-list").classList.remove("loading-list");
  $("#wfs-list").innerHTML = layers.length ? layers.map((layer) => `
    <article class="wfs-row">
      <div><strong>${escapeHtml(layer.titleEn || layer.typeName)}</strong><span>${escapeHtml(layer.typeName)} · ${number(layer.featureCount || 0)} features · ${escapeHtml(layer.geometryType && layer.geometryType !== "Unknown" ? layer.geometryType : "No geometry")}</span></div>
      <button class="icon-button" type="button" data-copy="${escapeHtml(layer.getFeatureUrl)}" title="Copy GetFeature URL" aria-label="Copy GetFeature URL for ${escapeHtml(layer.typeName)}">&#10697;</button>
    </article>`).join("") : '<p class="empty-state">No active WFS layers are currently published.</p>';
}

function renderFiles(files) {
  $("#file-count").textContent = number(files.length);
  $("#mbtiles-list").classList.remove("loading-list");
  $("#mbtiles-list").innerHTML = files.length ? files.map((file) => `
    <article class="file-row"><div><code>${escapeHtml(file.filename)}</code><span>${file.modified ? escapeHtml(file.modified) : "Modified time unavailable"}</span></div><strong>${bytes(file.sizeBytes)}</strong></article>`).join("") : '<p class="empty-state">No MBTiles files are present in server storage.</p>';
}

function renderStatus(status) {
  const lifetimeRequests = Number(status.requests?.tiles || 0) + Number(status.requests?.wfs || 0);
  const usage = status.usage24h || {};
  const recentRequests = Number(usage.tileRequests || 0) + Number(usage.wfsRequests || 0);
  const totalStorage = Number(status.storage?.totalBytes || 0);
  const availableStorage = Number(status.storage?.availableBytes || 0);
  const storageUsed = totalStorage ? Math.max(0, Math.min(100, (totalStorage - availableStorage) / totalStorage * 100)) : 0;
  $("#server-version").textContent = `v${status.version || "unknown"}`;
  $("#uptime").textContent = duration(status.uptimeSecs);
  $("#metric-status").textContent = "Operational";
  $("#metric-status-detail").textContent = "DB online · direct tile and WFS delivery";
  $("#metric-requests").textContent = number(recentRequests);
  $("#metric-tile-requests").textContent = number(usage.tileRequests);
  $("#metric-wfs-requests").textContent = number(usage.wfsRequests);
  $("#metric-clients").textContent = number(usage.uniqueClients);
  $("#metric-preload-workers").textContent = number(status.preload?.workers);
  $("#metric-preload-active").textContent = number(status.preload?.active);
  $("#metric-preload-queued").textContent = number(status.preload?.queued);
  $("#metric-storage").textContent = bytes(availableStorage);
  $("#metric-storage-detail").textContent = `${bytes(totalStorage - availableStorage)} of ${bytes(totalStorage)} filesystem space used`;
  $("#stat-datasets").textContent = number(status.datasets?.published);
  $("#stat-segments").textContent = number(status.mbtiles?.segments);
  $("#stat-tiles").textContent = number(status.mbtiles?.tiles);
  $("#stat-mbtiles-bytes").textContent = bytes(status.mbtiles?.bytes);
  $("#stat-wfs-active").textContent = `${number(status.wfs?.activeLayers)} / ${number(status.wfs?.layers)}`;
  $("#stat-features").textContent = number(status.wfs?.features);
  $("#stat-open-files").textContent = number(status.mbtiles?.openFiles);
  $("#stat-preload-capacity").textContent = number(status.preload?.capacity);
  $("#usage-tile-bytes").textContent = bytes(usage.tileBytes);
  $("#usage-wfs-bytes").textContent = bytes(usage.wfsBytes);
  $("#usage-client-types").textContent = Object.entries(usage.byClientType || {})
    .sort(([, left], [, right]) => right - left)
    .map(([type, count]) => `${type} ${number(count)}`)
    .join(" · ") || "None";
  $("#storage-used").style.width = `${storageUsed}%`;
  $("#storage-caption").textContent = `${storageUsed.toFixed(1)}% filesystem used · ${bytes(availableStorage)} available`;
  $("#service-pill").className = "status-pill";
  $("#service-state").textContent = "Operational";
  $("#updated-at").textContent = `Updated ${new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" })}`;
  $("#footer-status").textContent = `Operational · ${number(lifetimeRequests)} lifetime logged requests · auto-refresh 15s`;
}

async function refresh() {
  try {
    const [status, datasets, layers, files] = await Promise.all([
      json("/api/status"),
      json("/api/datasets/available"),
      json("/api/wfs/layers"),
      json("/api/mbtiles/index"),
    ]);
    renderStatus(status);
    renderDatasets(datasets);
    renderWfs(layers);
    renderFiles(files.files || []);
    setConnectionCards(datasets);
  } catch (error) {
    $("#service-pill").className = "status-pill failed";
    $("#service-state").textContent = "Degraded";
    $("#metric-status").textContent = "Unavailable";
    $("#metric-status-detail").textContent = error.message;
    $("#updated-at").textContent = "Connection failed";
    $("#footer-status").textContent = `Status check failed: ${error.message}`;
  }
}

async function copyText(text) {
  if (navigator.clipboard && window.isSecureContext) {
    await navigator.clipboard.writeText(text);
    return;
  }
  const input = document.createElement("textarea");
  input.value = text;
  input.style.position = "fixed";
  input.style.opacity = "0";
  document.body.append(input);
  input.select();
  document.execCommand("copy");
  input.remove();
}

document.addEventListener("click", async (event) => {
  const button = event.target.closest("[data-copy]");
  if (!button) return;
  try {
    await copyText(button.dataset.copy);
    const toast = $("#toast");
    toast.textContent = "Connection URL copied";
    toast.classList.add("visible");
    clearTimeout(toast.hideTimer);
    toast.hideTimer = setTimeout(() => toast.classList.remove("visible"), 1800);
  } catch {
    $("#toast").textContent = "Copy failed";
    $("#toast").classList.add("visible");
  }
});

refresh();
refreshTimer = setInterval(refresh, 15000);
window.addEventListener("beforeunload", () => clearInterval(refreshTimer));
