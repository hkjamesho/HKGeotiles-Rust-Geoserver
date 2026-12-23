"use strict";

const API = "/api/admin";
const tokenKey = "hkgeotiles.admin.token";
const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];
let liveSource;
const datasetRows = new Map();
const mbtilesRows = new Map();
const wfsRows = new Map();

function token() {
  return sessionStorage.getItem(tokenKey) || "";
}

function notify(message, error = false) {
  const node = $("#notice");
  node.textContent = message;
  node.classList.toggle("error", error);
}

function escapeHtml(value) {
  return String(value ?? "").replace(/[&<>"']/g, (char) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;"
  })[char]);
}

async function request(path, options = {}) {
  const headers = new Headers(options.headers || {});
  if (token()) headers.set("Authorization", `Bearer ${token()}`);
  if (options.body && !(options.body instanceof FormData) && !(options.body instanceof Blob)) {
    headers.set("Content-Type", "application/json");
    options.body = JSON.stringify(options.body);
  }
  const response = await fetch(`${API}${path}`, {...options, headers});
  const text = await response.text();
  let data;
  try { data = text ? JSON.parse(text) : {}; } catch { data = {message: text}; }
  if (!response.ok) {
    throw new Error(data.error || data.message || `Request failed (${response.status})`);
  }
  return data;
}

function showPasswordGate(currentPassword) {
  $("#login-view").hidden = true;
  $("#password-gate").hidden = false;
  $("#app-view").hidden = true;
  $("#session-actions").hidden = false;
  $("#session-state").textContent = "Password change required";
  if (currentPassword) $("#gate-current").value = currentPassword;
  if (liveSource) {
    liveSource.close();
    liveSource = null;
  }
}

function showApp(authenticated) {
  $("#login-view").hidden = authenticated;
  $("#password-gate").hidden = true;
  $("#app-view").hidden = !authenticated;
  $("#session-actions").hidden = !authenticated;
  if (authenticated) {
    $("#session-state").textContent = "Signed in";
    loadPanel("overview").catch(showError);
    connectLive();
  } else if (liveSource) {
    liveSource.close();
    liveSource = null;
  }
}

function showError(error) {
  const message = error.message || String(error);
  notify(message, true);
  if (!$("#login-view").hidden) $("#login-error").textContent = message;
}

async function checkSession() {
  if (!token()) {
    const status = await fetch(`${API}/auth`).then((r) => r.json());
    document.body.dataset.authConfigured = String(status.configured);
    if (status.mustChangePassword) {
      $("#login-title").textContent = "Administrator sign in";
      $("#login-description").textContent = "The initial password is password. You must change it after signing in, before the admin panel can be used.";
    } else if (!status.configured) {
      $("#login-title").textContent = "Create administrator password";
      $("#login-description").textContent = "Set the password for the first admin login.";
      $("#setup-confirm").hidden = false;
      $("#confirm-password").required = true;
      $("#password").autocomplete = "new-password";
      $("#login-submit").textContent = "Create password";
    }
    showApp(false);
    return;
  }
  try {
    const status = await fetch(`${API}/auth`, {
      headers: {Authorization: `Bearer ${token()}`}
    }).then((r) => r.json());
    if (!status.authenticated) sessionStorage.removeItem(tokenKey);
    if (status.authenticated && status.mustChangePassword) showPasswordGate();
    else showApp(Boolean(status.authenticated));
  } catch (error) {
    sessionStorage.removeItem(tokenKey);
    showApp(false);
    showError(error);
  }
}

$("#login-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  $("#login-error").textContent = "";
  try {
    const setup = document.body.dataset.authConfigured === "false";
    const result = await request(setup ? "/auth/setup" : "/auth", {
      method: "POST",
      body: setup
        ? {password: $("#password").value, confirmPassword: $("#confirm-password").value}
        : {password: $("#password").value}
    });
    sessionStorage.setItem(tokenKey, result.token);
    const currentPassword = $("#password").value;
    $("#password").value = "";
    if (result.mustChangePassword) showPasswordGate(currentPassword);
    else showApp(true);
  } catch (error) {
    $("#login-error").textContent = error.message;
  }
});

$("#force-password-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  $("#force-password-error").textContent = "";
  const form = event.currentTarget;
  if (form.elements.newPassword.value !== form.elements.confirmPassword.value) {
    $("#force-password-error").textContent = "New password confirmation does not match.";
    return;
  }
  try {
    const result = await request("/auth/password", {
      method: "PUT",
      body: {
        currentPassword: form.elements.currentPassword.value,
        newPassword: form.elements.newPassword.value
      }
    });
    sessionStorage.setItem(tokenKey, result.token);
    form.reset();
    showApp(true);
    notify("Admin password changed.");
  } catch (error) {
    $("#force-password-error").textContent = error.message;
  }
});

$("#logout").addEventListener("click", async () => {
  try { await request("/auth", {method: "DELETE"}); } catch { /* local sign-out still clears the token */ }
  sessionStorage.removeItem(tokenKey);
  showApp(false);
});

$$(".tab").forEach((tab) => tab.addEventListener("click", () => {
  $$(".tab").forEach((item) => item.classList.toggle("active", item === tab));
  $$(".panel").forEach((panel) => { panel.hidden = panel.id !== `panel-${tab.dataset.panel}`; });
  notify("");
  loadPanel(tab.dataset.panel).catch(showError);
}));

$$("[data-refresh]").forEach((button) => button.addEventListener("click", () => {
  const selected = $(".tab.active")?.dataset.panel || "overview";
  loadPanel(selected).catch(showError);
}));

async function loadPanel(name) {
  if (name === "overview") {
    $("#overview-data").textContent = JSON.stringify(await request("/overview"), null, 2);
  } else if (name === "datasets") {
    const rows = await request("/datasets");
    datasetRows.clear();
    for (const row of rows) datasetRows.set(row.id, row);
    $("#datasets-table").innerHTML = rows.map((row) => `<tr>
      <td><code>${escapeHtml(row.id)}</code></td>
      <td><strong>${escapeHtml(row.nameEn || "Unnamed")}</strong><br>${escapeHtml(row.nameZh || "")}<p class="table-description">${escapeHtml(row.description || "")}</p>${serviceLinks(row.id)}</td>
      <td>${escapeHtml(row.sourceType)}</td><td>${row.wmtsEnabled && !row.isHidden ? "Published" : "Off"}</td><td>${escapeHtml(row.status)}</td>
      <td>${row.isHidden ? "Yes" : "No"}</td><td>${row.isFeatured ? "Yes" : "No"}</td>
      <td class="row-actions"><button class="button secondary" data-edit-dataset="${escapeHtml(row.id)}">Edit</button>
        <button class="button secondary" data-wmts-toggle="${escapeHtml(row.id)}" data-enabled="${!row.wmtsEnabled}">${row.wmtsEnabled ? "Unpublish tiles" : "Publish tiles"}</button>
        <button class="button danger" data-delete-catalogue="${escapeHtml(row.id)}">Delete</button></td></tr>`).join("");
    $$("[data-edit-dataset]").forEach((button) => button.addEventListener("click", () => {
      openDatasetEditor(datasetRows.get(button.dataset.editDataset), "/datasets");
    }));
    $$("[data-wmts-toggle]").forEach((button) => button.addEventListener("click", async () => {
      try {
        await request("/datasets", {method: "PATCH", body: {id: button.dataset.wmtsToggle, wmtsEnabled: button.dataset.enabled === "true"}});
        notify(button.dataset.enabled === "true" ? "Tiles published to WMTS, WMS, and XYZ." : "Tiles unpublished.");
        await loadPanel("datasets");
      } catch (error) { showError(error); }
    }));
    $$("[data-delete-catalogue]").forEach((button) => button.addEventListener("click", async () => {
      const id = button.dataset.deleteCatalogue;
      if (!confirm(`Delete catalogue dataset ${id}? MBTiles files will be kept as orphan files.`)) return;
      try {
        await request(`/datasets?id=${encodeURIComponent(id)}`, {method: "DELETE"});
        notify("Dataset deleted. Any MBTiles files were kept.");
        await loadPanel("datasets");
      } catch (error) { showError(error); }
    }));
  } else if (name === "mbtiles") {
    const rows = await request("/mbtiles");
    mbtilesRows.clear();
    for (const row of rows) mbtilesRows.set(row.id, row);
    $("#mbtiles-table").innerHTML = rows.map((row) => {
      if (!row) return "";
      const segments = row.segments || [];
      const zooms = segments.map((segment) => `${segment.zoomMin}–${segment.zoomMax}`).join(", ");
      const datasetId = row.id || "";
      const datasetName = row.nameEn || row.nameZh || datasetId;
      return `<tr><td><strong>${escapeHtml(datasetName)}</strong><br><code>${escapeHtml(datasetId)}</code><p class="table-description">${escapeHtml(row.description || "")}</p>${serviceLinks(datasetId)}<p class="table-description">${row.wmtsEnabled && !row.isHidden ? "Published to WMTS, WMS, and XYZ" : "Not published"}</p></td>
        <td>${segments.length}</td><td>${formatBytes(row.totalBytes)}</td><td>${escapeHtml(zooms || "—")}</td>
        <td class="row-actions"><button class="button secondary" data-edit-mbtiles="${escapeHtml(datasetId)}">Edit metadata</button>
          <button class="button secondary" data-manage-segments="${escapeHtml(datasetId)}">Manage segments</button>
          <button class="button danger" data-delete-dataset="${escapeHtml(datasetId)}">Delete dataset</button></td></tr>`;
    }).join("");
    $$("[data-edit-mbtiles]").forEach((button) => button.addEventListener("click", () => {
      openDatasetEditor(mbtilesRows.get(button.dataset.editMbtiles), "/mbtiles");
    }));
    $$("[data-manage-segments]").forEach((button) => button.addEventListener("click", () => {
      openSegmentManager(mbtilesRows.get(button.dataset.manageSegments));
    }));
    $$("[data-delete-dataset]").forEach((button) => button.addEventListener("click", async () => {
      const id = button.dataset.deleteDataset;
      if (!confirm(`Delete MBTiles dataset ${id} and all unshared MBTiles files? This cannot be undone.`)) return;
      try {
        await request(`/mbtiles?id=${encodeURIComponent(id)}`, {method: "DELETE"});
        notify("Dataset and unshared files deleted.");
        await loadPanel("mbtiles");
      } catch (error) { showError(error); }
    }));
  } else if (name === "wfs") {
    const wfsParams = new URLSearchParams();
    if ($("#wfs-sort").value) wfsParams.set("sort", $("#wfs-sort").value);
    if ($("#wfs-category-filter").value.trim()) wfsParams.set("category", $("#wfs-category-filter").value.trim());
    const rows = await request(`/wfs/layers?${wfsParams}`);
    wfsRows.clear();
    for (const row of rows) wfsRows.set(row.id, row);
    $("#wfs-table").innerHTML = rows.map((row) => `<tr>
      <td><code>${escapeHtml(row.typeName)}</code></td>
      <td><strong>${escapeHtml(row.titleEn || "Unnamed")}</strong><br>${escapeHtml(row.titleZh || "")}<p class="table-description">${escapeHtml(row.abstract || "")}</p></td>
      <td>${escapeHtml(row.category || "Uncategorized")}</td><td>${Number(row.featureCount) || 0}</td><td>${Number(row.requestCount) || 0}</td><td>${row.isActive ? "Yes" : "No"}</td>
      <td class="row-actions"><button class="button secondary" data-edit-wfs="${escapeHtml(row.id)}">Edit</button>
        <button class="button secondary" data-wfs-toggle="${escapeHtml(row.id)}" data-active="${!row.isActive}">${row.isActive ? "Disable" : "Enable"}</button>
        <button class="button danger" data-delete-wfs="${escapeHtml(row.id)}">Delete</button></td></tr>`).join("");
    $$("[data-edit-wfs]").forEach((button) => button.addEventListener("click", () => {
      openWfsEditor(wfsRows.get(button.dataset.editWfs));
    }));
    $$("[data-wfs-toggle]").forEach((button) => button.addEventListener("click", async () => {
      try {
        await request("/wfs/layers", {method: "PATCH", body: {id: button.dataset.wfsToggle, isActive: button.dataset.active === "true"}});
        notify(`WFS layer ${button.dataset.active === "true" ? "enabled" : "disabled"}.`);
        await loadPanel("wfs");
      } catch (error) { showError(error); }
    }));
    $$("[data-delete-wfs]").forEach((button) => button.addEventListener("click", async () => {
      const id = button.dataset.deleteWfs;
      const layer = wfsRows.get(id);
      if (!confirm(`Delete WFS layer ${layer?.typeName || id} and its GeoJSON file? This cannot be undone.`)) return;
      try {
        await request(`/wfs/layers?id=${encodeURIComponent(id)}`, {method: "DELETE"});
        notify("WFS layer and GeoJSON file deleted.");
        await loadPanel("wfs");
      } catch (error) { showError(error); }
    }));
  } else if (name === "quota") {
    const [tile, wfs, bans, wfsBans, blocks] = await Promise.all([
      request("/mbtiles/quota"), request("/wfs/quota"),
      request("/mbtiles/quota/bans"), request("/wfs/quota/bans"),
      request("/mbtiles/quota/blocks")
    ]);
    setFormValues($("#tile-quota"), tile);
    setFormValues($("#wfs-quota"), wfs);
    renderBans("tile-bans-table", bans.bans || [], "tile");
    renderBans("wfs-bans-table", wfsBans.bans || [], "wfs");
    $("#tile-usage-table").innerHTML = (bans.topUsage || []).map((row) => `<tr><td>${escapeHtml(row.ip)}</td><td>${formatBytes(row.hourBytes)}</td><td>${formatBytes(row.dayBytes)}</td><td>${row.minuteRequests}</td></tr>`).join("") || `<tr><td colspan="4">No active usage.</td></tr>`;
    $("#ip-blocks-table").innerHTML = (blocks.blocks || []).map((row) => `<tr><td><code>${escapeHtml(row.cidr)}</code></td><td>${escapeHtml(row.note || "")}</td><td>${escapeHtml(row.createdAt || "")}</td><td><button class="button danger" data-remove-ip-block="${row.id}">Remove</button></td></tr>`).join("") || `<tr><td colspan="4">No manual blocks.</td></tr>`;
    $$("[data-remove-ip-block]").forEach((button) => button.addEventListener("click", async () => {
      if (!confirm("Remove this IP/CIDR block?")) return;
      try { await request(`/mbtiles/quota/blocks?id=${encodeURIComponent(button.dataset.removeIpBlock)}`, {method: "DELETE"}); await loadPanel("quota"); }
      catch (error) { showError(error); }
    }));
  } else if (name === "ua") {
    const status = $("#incident-status").value || "all";
    const [blocks, incidents, toggle] = await Promise.all([
      request("/ua-blocks"), request(`/ua-incidents?status=${encodeURIComponent(status)}&limit=100`), request("/ua-blocks/toggle")
    ]);
    $("#ua-toggle").checked = Boolean(toggle.enabled);
    $("#ua-blocks-table").innerHTML = (blocks.blocks || []).map((row) => `<tr><td><code>${escapeHtml(row.pattern)}</code></td><td>${escapeHtml(row.note || "")}</td><td>${escapeHtml(row.createdAt || "")}</td><td><button class="button danger" data-remove-ua-block="${row.id}">Remove</button></td></tr>`).join("") || `<tr><td colspan="4">No blocked patterns.</td></tr>`;
    $("#incident-counts").textContent = Object.entries(incidents.counts || {}).map(([key, value]) => `${key}: ${value}`).join(" · ");
    $("#incidents-table").innerHTML = incidents.incidents.map((row) => `<tr>
      <td>${escapeHtml(row.createdAt || "")}</td><td>${escapeHtml(row.ip)}</td><td>${escapeHtml(row.userAgent)}</td>
      <td>${escapeHtml(row.path)}</td><td>${escapeHtml(row.status)}</td>
      <td class="row-actions"><button class="button secondary" data-incident-status="reviewed" data-id="${row.id}">Review</button>
        <button class="button secondary" data-incident-status="ignored" data-id="${row.id}">Ignore</button>
        <button class="button danger" data-block="${row.id}">Block UA</button>
        <button class="button danger" data-delete-incident="${row.id}">Delete</button></td></tr>`).join("") || `<tr><td colspan="6">No incidents.</td></tr>`;
    $$("[data-remove-ua-block]").forEach((button) => button.addEventListener("click", async () => {
      if (!confirm("Remove this user-agent block?")) return;
      try { await request(`/ua-blocks?id=${encodeURIComponent(button.dataset.removeUaBlock)}`, {method: "DELETE"}); await loadPanel("ua"); }
      catch (error) { showError(error); }
    }));
    $$("[data-incident-status]").forEach((button) => button.addEventListener("click", async () => {
      try { await request("/ua-incidents", {method: "PATCH", body: {id: Number(button.dataset.id), status: button.dataset.incidentStatus}}); await loadPanel("ua"); }
      catch (error) { showError(error); }
    }));
    $$("[data-block]").forEach((button) => button.addEventListener("click", async () => {
      try { await request("/ua-incidents", {method: "POST", body: {id: Number(button.dataset.block)}}); await loadPanel("ua"); }
      catch (error) { showError(error); }
    }));
    $$("[data-delete-incident]").forEach((button) => button.addEventListener("click", async () => {
      if (!confirm("Delete this incident?")) return;
      try { await request(`/ua-incidents?id=${encodeURIComponent(button.dataset.deleteIncident)}`, {method: "DELETE"}); await loadPanel("ua"); }
      catch (error) { showError(error); }
    }));
  } else if (name === "logs") {
    const params = new URLSearchParams({
      service: $("#log-service").value,
      clientType: $("#log-client-type").value,
      days: $("#log-days").value || "7",
      limit: $("#log-limit").value || "200",
      ip: $("#log-ip").value.trim()
    });
    const data = await request(`/access-logs?${params}`);
    const summary = data.summary || {};
    const tile = summary.byService?.tile || {};
    const wfs = summary.byService?.wfs || {};
    $("#access-log-summary").innerHTML = `
      <article><span>Requests</span><strong>${Number(summary.requests) || 0}</strong></article>
      <article><span>Transferred</span><strong>${formatBytes(summary.bytes || 0)}</strong></article>
      <article><span>Unique IPs</span><strong>${Number(summary.uniqueIps) || 0}</strong></article>
      <article><span>Tiles</span><strong>${Number(tile.requests) || 0} · ${formatBytes(tile.bytes || 0)}</strong></article>
      <article><span>WFS</span><strong>${Number(wfs.requests) || 0} · ${formatBytes(wfs.bytes || 0)}</strong></article>
      <article><span>Client types</span><strong>${Object.entries(summary.byClientType || {}).map(([type, count]) => `${escapeHtml(type)} ${count}`).join(" · ") || "None"}</strong></article>`;
    $("#access-log-table").innerHTML = (data.logs || []).map((row) => `<tr>
      <td>${escapeHtml(row.ts || "")}</td><td>${escapeHtml(row.service.toUpperCase())}</td>
      <td><code>${escapeHtml(row.ip)}</code><br><span class="client-type">${escapeHtml(row.clientType)}</span></td>
      <td><strong>${escapeHtml(row.target || "-")}</strong><br>${escapeHtml(row.requestType || "-")}${row.zoom == null ? "" : ` · Z${Number(row.zoom)}`}</td>
      <td>${Number(row.statusCode) || 0}</td><td>${formatBytes(row.bytes || 0)}</td>
      <td>${escapeHtml(row.userAgent || "Unknown")}<p class="table-description">${escapeHtml(row.referer || "")}</p></td>
    </tr>`).join("") || `<tr><td colspan="7">No access records match this filter.</td></tr>`;
  } else if (name === "system") {
    const [cache, seo, tile, wfs, stats, diag] = await Promise.all([
      request("/cache"), request("/seo"), request("/mbtiles/bandwidth?period=daily&limit=30"),
      request("/wfs/bandwidth?days=30"), request("/mbtiles/stats"), request("/mbtiles/bandwidth/diag")
    ]);
    $("#cache-summary").textContent = JSON.stringify(cache, null, 2);
    $("#seo-settings").value = JSON.stringify(seo, null, 2);
    $("#tile-statistics").textContent = JSON.stringify(tile, null, 2);
    $("#wfs-statistics").textContent = JSON.stringify(wfs, null, 2);
    $("#dataset-statistics").textContent = JSON.stringify(stats, null, 2);
    $("#bandwidth-diagnostics").textContent = JSON.stringify(diag, null, 2);  }
}

function renderBans(targetId, bans, scope) {
  $(`#${targetId}`).innerHTML = bans.map((row) => `<tr><td>${escapeHtml(row.ip)}</td><td>${escapeHtml(row.banType)}</td><td>${formatBytes(row.bytesUsed)}</td><td>${escapeHtml(row.expiresAt)}</td><td><button class="button danger" data-release-ban="${escapeHtml(row.ip)}" data-scope="${scope}">Release</button></td></tr>`).join("") || `<tr><td colspan="5">No active bans.</td></tr>`;
  $$('[data-release-ban]', $(`#${targetId}`)).forEach((button) => button.addEventListener("click", async () => {
    try {
      const path = button.dataset.scope === "tile"
        ? `/mbtiles/quota/bans/${encodeURIComponent(button.dataset.releaseBan)}`
        : `/wfs/quota/bans?ip=${encodeURIComponent(button.dataset.releaseBan)}`;
      await request(path, {method: "DELETE"});
      notify("Ban released.");
      await loadPanel("quota");
    } catch (error) { showError(error); }
  }));
}

function openDatasetEditor(row, endpoint) {
  const creating = !row;
  row ||= {};
  const form = $("#dataset-edit-form");
  form.dataset.endpoint = endpoint;
  form.dataset.method = creating ? "POST" : "PATCH";
  form.elements.id.readOnly = !creating;
  form.elements.id.value = row.id || "";
  form.elements.nameEn.value = row.nameEn || "";
  form.elements.nameZh.value = row.nameZh || "";
  form.elements.description.value = row.description || "";
  form.elements.category.value = row.category || "";
  form.elements.status.value = row.status || "active";
  form.elements.sortOrder.value = Number(row.sortOrder || 0);
  form.elements.isHidden.checked = Boolean(row.isHidden);
  form.elements.isFeatured.checked = Boolean(row.isFeatured);
  form.elements.wmtsEnabled.checked = Boolean(row.wmtsEnabled);
  $("#dataset-edit-title").textContent = creating ? "Add dataset" : `Edit ${row.id}`;
  $("#dataset-dialog").showModal();
}

function openWfsEditor(row) {
  if (!row) return;
  const form = $("#wfs-edit-form");
  form.elements.id.value = row.id || "";
  form.elements.typeName.value = row.typeName || "";
  form.elements.titleEn.value = row.titleEn || "";
  form.elements.titleZh.value = row.titleZh || "";
  form.elements.abstract.value = row.abstract || "";
  form.elements.category.value = row.category || "";
  form.elements.color.value = row.color || "#2196f3";
  form.elements.isActive.checked = Boolean(row.isActive);
  $("#wfs-edit-title").textContent = `Edit ${row.titleEn || row.typeName || row.id}`;
  $("#wfs-dialog").showModal();
}

function openSegmentManager(row) {
  if (!row) return;
  $("#segment-manager-title").textContent = `Manage ${row.id} segments`;
  renderSegments(row);
  $("#segments-dialog").showModal();
}

function renderSegments(row) {
  const container = $("#segments-list");
  const segments = row.segments || [];
  container.innerHTML = segments.length ? segments.map((segment) => `<div class="segment-row" data-segment-row="${escapeHtml(segment.id)}">
    <div><strong>${escapeHtml(segment.filename)}</strong><small>${formatBytes(segment.fileSize)} · ${Number(segment.tileCount || 0).toLocaleString()} tiles · ${segment.fileExists ? "file present" : "file missing"}</small></div>
    <label>Min zoom<input data-segment-min type="number" min="0" max="30" value="${Number(segment.zoomMin)}"></label>
    <label>Max zoom<input data-segment-max type="number" min="0" max="30" value="${Number(segment.zoomMax)}"></label>
    <button class="button secondary" data-save-segment="${escapeHtml(segment.id)}">Save range</button>
    <button class="button danger" data-remove-segment="${escapeHtml(segment.id)}" data-filename="${escapeHtml(segment.filename)}">Remove</button>
  </div>`).join("") : "<p>No segments.</p>";
  $$('[data-save-segment]', container).forEach((button) => button.addEventListener("click", async () => {
    const item = button.closest("[data-segment-row]");
    try {
      await request("/mbtiles/segments", {method: "PATCH", body: {
        id: button.dataset.saveSegment,
        zoomMin: Number($("[data-segment-min]", item).value),
        zoomMax: Number($("[data-segment-max]", item).value)
      }});
      notify("Segment zoom range saved.");
      await refreshSegmentManager(row.id);
    } catch (error) { showError(error); }
  }));
  $$('[data-remove-segment]', container).forEach((button) => button.addEventListener("click", async () => {
    if (!confirm(`Remove segment ${button.dataset.filename}? Its file will be deleted if no other dataset uses it.`)) return;
    try {
      await request(`/mbtiles/segments?id=${encodeURIComponent(button.dataset.removeSegment)}`, {method: "DELETE"});
      notify("Segment removed.");
      await refreshSegmentManager(row.id);
    } catch (error) { showError(error); }
  }));
}

async function refreshSegmentManager(id) {
  await loadPanel("mbtiles");
  const updated = mbtilesRows.get(id);
  if (updated) renderSegments(updated);
  else $("#segments-dialog").close();
}

function setFormValues(form, values) {
  for (const [name, value] of Object.entries(values)) {
    const input = form.elements.namedItem(name);
    if (input) input.value = value;
  }
}

function serviceUrls(id) {
  const origin = window.location.origin;
  return {
    wmts: `${origin}/api/wmts?SERVICE=WMTS&REQUEST=GetCapabilities`,
    wms: `${origin}/api/wms?SERVICE=WMS&REQUEST=GetCapabilities`,
    xyz: `${origin}/api/tiles/dataset/${id}/{z}/{x}/{y}.png`
  };
}

function serviceLinks(id) {
  const links = serviceUrls(id);
  return `<div class="service-links">
    <button class="button secondary" type="button" data-copy="${escapeHtml(links.wmts)}">Copy WMTS</button>
    <button class="button secondary" type="button" data-copy="${escapeHtml(links.wms)}">Copy WMS</button>
    <button class="button secondary" type="button" data-copy="${escapeHtml(links.xyz)}">Copy XYZ</button>
  </div>`;
}

document.addEventListener("click", async (event) => {
  const button = event.target.closest("[data-copy]");
  if (!button?.dataset.copy) return;
  event.preventDefault();
  try {
    await navigator.clipboard.writeText(button.dataset.copy);
    notify("Copied service URL.");
  } catch {
    notify("Copy failed.", true);
  }
});

function formatBytes(bytes) {
  const size = Number(bytes || 0);
  if (size < 1024) return `${size} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = size / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
  return `${value.toFixed(1)} ${units[unit]}`;
}

$("#dataset-edit-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const form = event.currentTarget;
  const body = {
    id: form.elements.id.value,
    nameEn: form.elements.nameEn.value.trim(),
    nameZh: form.elements.nameZh.value.trim(),
    description: form.elements.description.value.trim(),
    category: form.elements.category.value.trim(),
    status: form.elements.status.value.trim(),
    sortOrder: Number(form.elements.sortOrder.value),
    isHidden: form.elements.isHidden.checked,
    isFeatured: form.elements.isFeatured.checked,
    wmtsEnabled: form.elements.wmtsEnabled.checked
  };
  try {
    await request(form.dataset.endpoint, {method: form.dataset.method || "PATCH", body});
    $("#dataset-dialog").close();
    notify(form.dataset.method === "POST" ? "Dataset created." : "Dataset details saved.");
    await loadPanel($(".tab.active")?.dataset.panel || "datasets");
  } catch (error) { showError(error); }
});

$("#dataset-edit-cancel").addEventListener("click", () => $("#dataset-dialog").close());
$("#add-dataset").addEventListener("click", () => openDatasetEditor(null, "/datasets"));
$("#segments-close").addEventListener("click", () => $("#segments-dialog").close());

$("#wfs-sort").addEventListener("change", () => loadPanel("wfs").catch(showError));
$("#wfs-filter-form").addEventListener("submit", (event) => { event.preventDefault(); loadPanel("wfs").catch(showError); });

$("#wfs-edit-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const form = event.currentTarget;
  try {
    await request("/wfs/layers", {method: "PATCH", body: {
      id: form.elements.id.value,
      typeName: form.elements.typeName.value.trim(),
      titleEn: form.elements.titleEn.value.trim(),
      titleZh: form.elements.titleZh.value.trim(),
      abstract: form.elements.abstract.value.trim(),
      category: form.elements.category.value.trim(),
      color: form.elements.color.value,
      isActive: form.elements.isActive.checked
    }});
    $("#wfs-dialog").close();
    notify("WFS layer details saved.");
    await loadPanel("wfs");
  } catch (error) { showError(error); }
});

$("#wfs-edit-cancel").addEventListener("click", () => $("#wfs-dialog").close());

$("#tile-quota").addEventListener("submit", (event) => saveQuota(event, "/mbtiles/quota"));
$("#wfs-quota").addEventListener("submit", (event) => saveQuota(event, "/wfs/quota"));
async function saveQuota(event, path) {
  event.preventDefault();
  const body = Object.fromEntries(new FormData(event.currentTarget).entries());
  for (const key of Object.keys(body)) body[key] = Number(body[key]);
  try {
    await request(path, {method: "PUT", body});
    notify("Quota settings saved.");
  } catch (error) { showError(error); }
}

$("#ua-toggle").addEventListener("change", async (event) => {
  try { await request("/ua-blocks/toggle", {method: "POST", body: {enabled: event.target.checked}}); }
  catch (error) { showError(error); event.target.checked = !event.target.checked; }
});

$("#ua-add").addEventListener("submit", async (event) => {
  event.preventDefault();
  const body = Object.fromEntries(new FormData(event.currentTarget).entries());
  try { await request("/ua-blocks", {method: "POST", body}); event.currentTarget.reset(); await loadPanel("ua"); }
  catch (error) { showError(error); }
});

$("#incident-status").addEventListener("change", () => loadPanel("ua").catch(showError));
$("#access-log-filter").addEventListener("submit", (event) => {
  event.preventDefault();
  loadPanel("logs").catch(showError);
});
$("#access-log-prune").addEventListener("click", async () => {
  const days = Number($("#access-log-retention").value);
  if (!confirm(`Delete tile and WFS access logs older than ${days} days? Aggregated tile totals are retained.`)) return;
  try {
    const result = await request(`/mbtiles/bandwidth?days=${days}`, {method: "DELETE"});
    notify(`Pruned ${result.tileRows} tile and ${result.wfsRows} WFS log rows.`);
    await loadPanel("logs");
  } catch (error) { showError(error); }
});

$("#ip-block-add").addEventListener("submit", async (event) => {
  event.preventDefault();
  try {
    await request("/mbtiles/quota/blocks", {method: "POST", body: Object.fromEntries(new FormData(event.currentTarget).entries())});
    event.currentTarget.reset();
    notify("IP block added.");
    await loadPanel("quota");
  } catch (error) { showError(error); }
});

$("#upload-file").addEventListener("change", () => {
  const file = $("#upload-file").files[0];
  if (!file) return;
  $("#upload-filename").value = file.name;
  if (!$("#dataset-id").value) $("#dataset-id").value = file.name.replace(/\.mbtiles$/i, "").replace(/[^A-Za-z0-9_.-]/g, "_");
});

$("#upload-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const file = $("#upload-file").files[0];
  if (!file) return;
  const uploadId = crypto.randomUUID();
  const status = $("#upload-status");
  const progress = $("#upload-progress");
  progress.hidden = false;
  progress.value = 0;
  try {
    const config = await request("/mbtiles/upload-config");
    const chunkSize = Number(config.chunkSizeBytes);
    const maxUploadBytes = Number(config.maxSingleUploadBytes);
    if (!Number.isSafeInteger(chunkSize) || chunkSize < 1) throw new Error("Server returned an invalid chunk size");
    if (!Number.isSafeInteger(maxUploadBytes) || maxUploadBytes < 1) throw new Error("Server returned an invalid upload limit");
    if (file.size > maxUploadBytes) {
      throw new Error(`MBTiles file is ${formatBytes(file.size)}; the configured maximum is ${formatBytes(maxUploadBytes)}. Increase upload.max_single_upload_bytes in config.toml.`);
    }
    const total = Math.ceil(file.size / chunkSize);
    status.textContent = `Uploading 0/${total} chunks…`;
    for (let index = 0; index < total; index++) {
      const chunk = file.slice(index * chunkSize, Math.min(file.size, (index + 1) * chunkSize));
      await request(`/mbtiles/upload-chunk?uploadId=${encodeURIComponent(uploadId)}&chunkIndex=${index}&totalChunks=${total}`, {
        method: "POST", headers: {"Content-Type": "application/octet-stream"}, body: chunk
      });
      progress.value = Math.round(((index + 1) / total) * 90);
      status.textContent = `Uploading ${index + 1}/${total} chunks…`;
    }
    const body = {
      uploadId, filename: $("#upload-filename").value,
      datasetId: $("#dataset-id").value,
      zoomMin: $("#zoom-min").value === "" ? null : Number($("#zoom-min").value),
      zoomMax: $("#zoom-max").value === "" ? null : Number($("#zoom-max").value)
    };
    const result = await request("/mbtiles/upload-assemble", {method: "POST", body});
    progress.value = 100;
    const publishedId = $("#dataset-id").value.trim();
    const links = serviceUrls(publishedId);
    status.textContent = `Uploaded ${result.filename} (${formatBytes(result.fileSize)}). Published ${publishedId}. WMTS ${links.wmts} · WMS ${links.wms} · XYZ ${links.xyz}`;
    notify(`Published ${publishedId} to WMTS, WMS, and XYZ.`);
    await loadPanel("mbtiles");
  } catch (error) {
    status.textContent = error.message;
    showError(error);
    try { await request(`/mbtiles/upload-chunk?uploadId=${encodeURIComponent(uploadId)}`, {method: "DELETE"}); } catch { /* keep the original failure visible */ }
  }
});

$("#wfs-upload").addEventListener("submit", async (event) => {
  event.preventDefault();
  try {
    const result = await request("/wfs/upload", {method: "POST", body: new FormData(event.currentTarget)});
    event.currentTarget.reset();
    const geometry = result.geometryType && result.geometryType !== "Unknown" ? result.geometryType : "No geometry";
    notify(`WFS layer uploaded: ${Number(result.featureCount) || 0} features, ${geometry}.`);
    await loadPanel("wfs");
  } catch (error) { showError(error); }
});

async function showOrphans() {
  const data = await request("/mbtiles/orphans");
  $("#mbtiles-output").hidden = true;
  $("#orphan-manager").hidden = false;
  $("#orphan-files").innerHTML = (data.files || []).map((file) => `<tr><td><code>${escapeHtml(file.filename)}</code></td><td>${formatBytes(file.sizeBytes)}</td><td><button class="button danger" data-delete-orphan="${escapeHtml(file.filename)}">Delete</button></td></tr>`).join("") || `<tr><td colspan="3">No orphan MBTiles files.</td></tr>`;
  $("#orphan-chunks").innerHTML = (data.chunkDirs || []).map((chunk) => `<tr><td><code>${escapeHtml(chunk.uploadId)}</code></td><td>${chunk.parts}</td><td>${formatBytes(chunk.sizeBytes)}</td><td><button class="button danger" data-delete-chunk="${escapeHtml(chunk.uploadId)}">Delete</button></td></tr>`).join("") || `<tr><td colspan="4">No incomplete chunks.</td></tr>`;
  $("#orphan-total").textContent = `${(data.files || []).length} files, ${formatBytes(data.totalBytes || 0)}`;
  $$("[data-delete-orphan]").forEach((button) => button.addEventListener("click", async () => {
    if (!confirm(`Delete orphan file ${button.dataset.deleteOrphan}?`)) return;
    await request(`/mbtiles/orphans?filename=${encodeURIComponent(button.dataset.deleteOrphan)}`, {method: "DELETE"});
    await showOrphans();
  }));
  $$("[data-delete-chunk]").forEach((button) => button.addEventListener("click", async () => {
    if (!confirm(`Delete incomplete upload ${button.dataset.deleteChunk}?`)) return;
    await request(`/mbtiles/orphans?uploadId=${encodeURIComponent(button.dataset.deleteChunk)}`, {method: "DELETE"});
    await showOrphans();
  }));
}

$("#show-orphans").addEventListener("click", () => showOrphans().catch(showError));
$("#delete-all-orphans").addEventListener("click", async () => {
  if (!confirm("Delete every orphan MBTiles file and incomplete upload?")) return;
  try { await request("/mbtiles/orphans", {method: "DELETE"}); notify("Orphan storage cleaned."); await showOrphans(); }
  catch (error) { showError(error); }
});

$("#disk-usage").addEventListener("click", async () => {
  try { $("#orphan-manager").hidden = true; $("#mbtiles-output").hidden = false; $("#mbtiles-output").textContent = JSON.stringify(await request("/disk-usage"), null, 2); }
  catch (error) { showError(error); }
});

$("#password-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  const form = event.currentTarget;
  if (form.elements.newPassword.value !== form.elements.confirmPassword.value) return showError(new Error("New password confirmation does not match."));
  try {
    const result = await request("/auth/password", {method: "PUT", body: {currentPassword: form.elements.currentPassword.value, newPassword: form.elements.newPassword.value}});
    sessionStorage.setItem(tokenKey, result.token);
    form.reset();
    notify("Admin password changed. Existing sessions were revoked.");
    connectLive();
  } catch (error) { showError(error); }
});

$("#seo-form").addEventListener("submit", async (event) => {
  event.preventDefault();
  try {
    await request("/seo", {method: "PUT", body: JSON.parse($("#seo-settings").value)});
    notify("SEO settings saved.");
  } catch (error) { showError(error); }
});


$("#clear-cache").addEventListener("click", async () => {
  const name = $("#cache-name").value;
  if (!confirm(`Clear the ${name} cache?`)) return;
  try { await request(`/cache?name=${encodeURIComponent(name)}`, {method: "DELETE"}); notify("Cache cleared."); await loadPanel("system"); }
  catch (error) { showError(error); }
});
$("#reload-runtime").addEventListener("click", async () => {
  try { await request("/cache", {method: "PATCH"}); notify("Runtime configuration reloaded."); }
  catch (error) { showError(error); }
});
$("#run-migrations").addEventListener("click", async () => {
  if (!confirm("Run database migrations now?")) return;
  try { const result = await request("/migrate", {method: "POST"}); notify(`Schema is at version ${result.schemaVersion}.`); }
  catch (error) { showError(error); }
});
$("#run-rollup").addEventListener("click", async () => {
  try { await request("/stats/rollup", {method: "POST"}); notify("Statistics rollup completed."); await loadPanel("system"); }
  catch (error) { showError(error); }
});
$("#prune-logs").addEventListener("click", async () => {
  const days = Number($("#retention-days").value);
  if (!confirm(`Delete access logs older than ${days} days?`)) return;
  try { const result = await request(`/mbtiles/bandwidth?days=${days}`, {method: "DELETE"}); notify(`Pruned ${result.tileRows} tile and ${result.wfsRows} WFS log rows.`); await loadPanel("system"); }
  catch (error) { showError(error); }
});

function connectLive() {
  if (liveSource) liveSource.close();
  liveSource = new EventSource(`${API}/ua-live?token=${encodeURIComponent(token())}`);
  liveSource.onmessage = (event) => {
    const output = $("#live-events");
    output.textContent = `${event.data}\n${output.textContent}`.slice(0, 10000);
  };
}

checkSession().catch(showError);
