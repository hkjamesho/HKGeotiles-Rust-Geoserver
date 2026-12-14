"use strict";

const API = "/api/admin";
const tokenKey = "hkgeotiles.admin.token";
const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];
let liveSource;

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

function safeHref(value) {
  try {
    const url = new URL(String(value), location.origin);
    return ["http:", "https:"].includes(url.protocol) ? escapeHtml(url.href) : "#";
  } catch {
    return "#";
  }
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

function showApp(authenticated) {
  $("#login-view").hidden = authenticated;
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
  notify(error.message || String(error), true);
}

async function checkSession() {
  if (!token()) {
    const status = await fetch(`${API}/auth`).then((r) => r.json());
    if (!status.configured) {
      $("#login-error").textContent = "No admin password is configured. Run `hkgeotiles-server set-admin-password` on the server.";
    }
    showApp(false);
    return;
  }
  try {
    const status = await fetch(`${API}/auth`, {
      headers: {Authorization: `Bearer ${token()}`}
    }).then((r) => r.json());
    if (!status.authenticated) sessionStorage.removeItem(tokenKey);
    showApp(Boolean(status.authenticated));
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
    const result = await request("/auth", {
      method: "POST",
      body: {password: $("#password").value}
    });
    sessionStorage.setItem(tokenKey, result.token);
    $("#password").value = "";
    showApp(true);
  } catch (error) {
    $("#login-error").textContent = error.message;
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
    $("#datasets-table").innerHTML = rows.map((row) => `<tr>
      <td><code>${escapeHtml(row.id)}</code></td><td>${escapeHtml(row.nameEn)}<br>${escapeHtml(row.nameZh)}</td>
      <td>${escapeHtml(row.sourceType)}</td><td>${escapeHtml(row.status)}</td>
      <td>${row.isHidden ? "Yes" : "No"}</td><td>${row.isFeatured ? "Yes" : "No"}</td>
      <td><button class="button secondary" data-wmts-toggle="${escapeHtml(row.id)}" data-enabled="${!row.wmtsEnabled}">${row.wmtsEnabled ? "Disable" : "Enable"}</button></td></tr>`).join("");
    $$("[data-wmts-toggle]").forEach((button) => button.addEventListener("click", async () => {
      try {
        await request("/mbtiles", {method: "PATCH", body: {id: button.dataset.wmtsToggle, wmtsEnabled: button.dataset.enabled === "true"}});
        await loadPanel("datasets");
      } catch (error) { showError(error); }
    }));
  } else if (name === "mbtiles") {
    const rows = await request("/mbtiles");
    $("#mbtiles-table").innerHTML = rows.map((row) => {
      const segments = row.segments || [];
      const zooms = segments.map((segment) => `${segment.zoomMin}–${segment.zoomMax}`).join(", ");
      return `<tr><td><strong>${escapeHtml(row.dataset.nameEn)}</strong><br><code>${escapeHtml(row.dataset.id)}</code></td>
        <td>${segments.length}</td><td>${formatBytes(row.totalBytes)}</td><td>${escapeHtml(zooms || "—")}</td>
        <td><button class="button danger" data-delete-dataset="${escapeHtml(row.dataset.id)}">Delete dataset</button></td></tr>`;
    }).join("");
    $$("[data-delete-dataset]").forEach((button) => button.addEventListener("click", async () => {
      if (!confirm(`Delete MBTiles dataset ${button.dataset.deleteDataset}?`)) return;
      try {
        await request(`/mbtiles?id=${encodeURIComponent(button.dataset.deleteDataset)}`, {method: "DELETE"});
        notify("Dataset and unshared files deleted.");
        await loadPanel("mbtiles");
      } catch (error) { showError(error); }
    }));
  } else if (name === "wfs") {
    const rows = await request("/wfs/layers");
    $("#wfs-table").innerHTML = rows.map((row) => `<tr>
      <td><code>${escapeHtml(row.typeName)}</code></td><td>${escapeHtml(row.titleEn)}</td>
      <td>${row.featureCount}</td><td>${row.requestCount}</td><td>${row.isActive ? "Yes" : "No"}</td>
      <td><button class="button secondary" data-wfs-toggle="${escapeHtml(row.id)}" data-active="${!row.isActive}">${row.isActive ? "Disable" : "Enable"}</button></td></tr>`).join("");
    $$("[data-wfs-toggle]").forEach((button) => button.addEventListener("click", async () => {
      try {
        await request("/wfs/layers", {method: "PATCH", body: {id: button.dataset.wfsToggle, isActive: button.dataset.active === "true"}});
        await loadPanel("wfs");
      } catch (error) { showError(error); }
    }));
  } else if (name === "csdi") {
    const rows = await request("/csdi/layers");
    $("#csdi-table").innerHTML = rows.map((row) => `<tr>
      <td>${escapeHtml(row.dept)}</td><td>${escapeHtml(row.titleEn)}<br><a href="${safeHref(row.serviceUrl)}" rel="noreferrer noopener">${escapeHtml(row.serviceUrl)}</a></td>
      <td>${escapeHtml(row.serviceType)}</td><td>${row.isActive ? "Yes" : "No"}</td>
      <td><button class="button secondary" data-csdi-toggle="${escapeHtml(row.id)}" data-active="${!row.isActive}">${row.isActive ? "Disable" : "Enable"}</button></td></tr>`).join("");
    $$("[data-csdi-toggle]").forEach((button) => button.addEventListener("click", async () => {
      try {
        await request("/csdi/layers", {method: "PATCH", body: {id: button.dataset.csdiToggle, isActive: button.dataset.active === "true"}});
        await loadPanel("csdi");
      } catch (error) { showError(error); }
    }));
  } else if (name === "quota") {
    const [tile, wfs, bans, wfsBans] = await Promise.all([
      request("/mbtiles/quota"), request("/wfs/quota"),
      request("/mbtiles/quota/bans"), request("/wfs/quota/bans")
    ]);
    setFormValues($("#tile-quota"), tile);
    setFormValues($("#wfs-quota"), wfs);
    $("#tile-bans").textContent = JSON.stringify(bans, null, 2);
    $("#wfs-bans").textContent = JSON.stringify(wfsBans, null, 2);
  } else if (name === "ua") {
    const [blocks, incidents, toggle] = await Promise.all([
      request("/ua-blocks"), request("/ua-incidents?limit=100"), request("/ua-blocks/toggle")
    ]);
    $("#ua-toggle").checked = Boolean(toggle.enabled);
    $("#ua-blocks").textContent = JSON.stringify(blocks, null, 2);
    $("#incidents-table").innerHTML = incidents.incidents.map((row) => `<tr>
      <td>${escapeHtml(row.createdAt)}</td><td>${escapeHtml(row.ip)}</td><td>${escapeHtml(row.userAgent)}</td>
      <td>${escapeHtml(row.path)}</td><td>${escapeHtml(row.status)}</td>
      <td><button class="button secondary" data-review="${row.id}">Review</button><button class="button danger" data-block="${row.id}">Block UA</button></td></tr>`).join("");
    $$("[data-review]").forEach((button) => button.addEventListener("click", async () => {
      try { await request("/ua-incidents", {method: "PATCH", body: {id: Number(button.dataset.review), status: "reviewed"}}); await loadPanel("ua"); }
      catch (error) { showError(error); }
    }));
    $$("[data-block]").forEach((button) => button.addEventListener("click", async () => {
      try { await request("/ua-incidents", {method: "POST", body: {id: Number(button.dataset.block)}}); await loadPanel("ua"); }
      catch (error) { showError(error); }
    }));
  }
}

function setFormValues(form, values) {
  for (const [name, value] of Object.entries(values)) {
    const input = form.elements.namedItem(name);
    if (input) input.value = value;
  }
}

function formatBytes(bytes) {
  const size = Number(bytes || 0);
  if (size < 1024) return `${size} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = size / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
  return `${value.toFixed(1)} ${units[unit]}`;
}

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
    if (!Number.isSafeInteger(chunkSize) || chunkSize < 1) throw new Error("Server returned an invalid chunk size");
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
    status.textContent = `Uploaded ${result.filename} (${formatBytes(result.fileSize)}).`;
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
    await request("/wfs/upload", {method: "POST", body: new FormData(event.currentTarget)});
    event.currentTarget.reset();
    notify("WFS layer uploaded.");
    await loadPanel("wfs");
  } catch (error) { showError(error); }
});

$("#catalogue-import").addEventListener("submit", async (event) => {
  event.preventDefault();
  const file = $("#catalogue-file").files[0];
  if (!file) return;
  try {
    const content = JSON.parse(await file.text());
    const result = await request("/csdi/catalogue-import", {method: "POST", body: content});
    notify(`Catalogue import finished: ${JSON.stringify(result.result || result)}`);
    await loadPanel("csdi");
  } catch (error) { showError(error); }
});

$("#show-orphans").addEventListener("click", async () => {
  try { $("#mbtiles-output").hidden = false; $("#mbtiles-output").textContent = JSON.stringify(await request("/mbtiles/orphans"), null, 2); }
  catch (error) { showError(error); }
});

$("#disk-usage").addEventListener("click", async () => {
  try { $("#mbtiles-output").hidden = false; $("#mbtiles-output").textContent = JSON.stringify(await request("/disk-usage"), null, 2); }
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
