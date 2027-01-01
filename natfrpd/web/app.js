/* natfrpd WebUI — vanilla JS, 无框架依赖 */

(function () {
  "use strict";

  const $ = (sel) => document.querySelector(sel);
  const state = {
    token: localStorage.getItem("natfrpd_token") || "",
    page: "overview",
    ws: null,
    wsAlive: false,
  };

  // ---------- 工具 ----------

  async function api(path, opts = {}) {
    const headers = Object.assign({}, opts.headers || {});
    if (state.token) headers["Authorization"] = "Bearer " + state.token;
    if (opts.body && typeof opts.body === "object") {
      headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(opts.body);
    }
    const res = await fetch(path, Object.assign({}, opts, { headers }));
    let data = {};
    try { data = await res.json(); } catch (e) { /* empty */ }
    if (res.status === 401 && !path.endsWith("/login")) {
      showAuth();
      throw new Error(data.error || "unauthorized");
    }
    if (!res.ok) throw new Error(data.error || "HTTP " + res.status);
    return data;
  }

  let toastTimer = null;
  function toast(msg, ms = 2200) {
    const el = $("#toast");
    el.textContent = msg;
    el.classList.remove("hidden");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.add("hidden"), ms);
  }

  function fmtUptime(s) {
    if (s == null) return "—";
    const d = Math.floor(s / 86400);
    const h = Math.floor((s % 86400) / 3600);
    const m = Math.floor((s % 3600) / 60);
    if (d > 0) return d + "天 " + h + "时";
    if (h > 0) return h + "时 " + m + "分";
    return m + "分 " + (s % 60) + "秒";
  }

  const stateText = { stopped: "已停止", starting: "启动中", running: "运行中", crashed: "已崩溃" };

  // ---------- 认证 ----------

  let needsSetup = false;

  function showAuth() {
    state.token = "";
    localStorage.removeItem("natfrpd_token");
    $("#app-layer").classList.add("hidden");
    $("#auth-layer").classList.remove("hidden");
    closeWs();
  }

  function showApp() {
    $("#auth-layer").classList.add("hidden");
    $("#app-layer").classList.remove("hidden");
    openWs();
    refreshStatus();
    loadTunnels();
    loadSettings();
  }

  async function tryLogin(password) {
    const errEl = $("#auth-error");
    errEl.classList.add("hidden");
    try {
      const data = await api("/api/login", { method: "POST", body: { password } });
      if (data.needs_setup) {
        needsSetup = true;
        $("#setup-hint").classList.remove("hidden");
        $("#auth-btn").textContent = "设置密码并进入";
        errEl.textContent = "尚未设置管理密码";
        errEl.classList.remove("hidden");
        return;
      }
      state.token = data.token;
      localStorage.setItem("natfrpd_token", state.token);
      showApp();
    } catch (e) {
      errEl.textContent = e.message === "bad_password" ? "密码错误" : e.message;
      errEl.classList.remove("hidden");
    }
  }

  async function trySetup(password) {
    const errEl = $("#auth-error");
    try {
      const data = await api("/api/setup", { method: "POST", body: { password } });
      state.token = data.token;
      localStorage.setItem("natfrpd_token", state.token);
      showApp();
    } catch (e) {
      errEl.textContent = e.message;
      errEl.classList.remove("hidden");
    }
  }

  $("#auth-btn").addEventListener("click", () => {
    const pw = $("#auth-pass").value;
    if (!pw) return;
    if (needsSetup) trySetup(pw); else tryLogin(pw);
  });
  $("#auth-pass").addEventListener("keydown", (e) => {
    if (e.key === "Enter") $("#auth-btn").click();
  });
  $("#logout-btn").addEventListener("click", async () => {
    try { await api("/api/logout", { method: "POST" }); } catch (e) { /* ignore */ }
    showAuth();
  });

  // ---------- 页面切换 ----------

  document.querySelectorAll(".nav-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll(".nav-btn").forEach((b) => b.classList.remove("active"));
      document.querySelectorAll(".page").forEach((p) => p.classList.remove("active"));
      btn.classList.add("active");
      const page = btn.dataset.page;
      $("#page-" + page).classList.add("active");
      state.page = page;
      if (page === "overview") refreshStatus();
      if (page === "tunnels") loadTunnels();
    });
  });

  // ---------- 概览 ----------

  async function refreshStatus() {
    try {
      const s = await api("/api/status");
      const badge = $("#svc-badge");
      if (s.running) { badge.textContent = "运行中"; badge.className = "badge ok"; }
      else { badge.textContent = "已停止"; badge.className = "badge err"; }

      const ovSvc = $("#ov-svc");
      ovSvc.textContent = s.running ? "运行中" : "已停止";
      ovSvc.className = "stat-value " + (s.running ? "ok" : "err");
      $("#ov-svc-sub").textContent = s.running ? "uptime " + fmtUptime(s.uptime_secs) : "服务未在处理隧道";

      const running = s.tunnels.filter((t) => t.state === "running").length;
      $("#ov-tunnels").textContent = running + " / " + s.tunnels.length;

      const ovFrpc = $("#ov-frpc");
      ovFrpc.textContent = s.frpc_installed ? "已安装" : "未找到";
      ovFrpc.className = "stat-value " + (s.frpc_installed ? "ok" : "err");
      $("#ov-frpc-sub").textContent = s.frpc_path;

      $("#ov-uptime").textContent = fmtUptime(s.uptime_secs);

      const list = $("#ov-tunnel-list");
      if (!s.tunnels.length) {
        list.innerHTML = '<p class="empty-hint">暂无隧道，前往「隧道」页添加</p>';
      } else {
        list.innerHTML = s.tunnels.map((t) => `
          <div class="mini-tunnel">
            <span class="dot ${t.state}"></span>
            <span class="name">${esc(t.name)}</span>
            <span class="meta">${esc(t.type.toUpperCase())} · ${esc(t.server)} → ${esc(t.local)} · ${stateText[t.state] || t.state}</span>
          </div>`).join("");
      }
    } catch (e) { /* unauthorized handled in api() */ }
  }

  // ---------- 隧道 ----------

  async function loadTunnels() {
    try {
      const data = await api("/api/tunnels");
      const list = $("#tunnel-list");
      if (!data.tunnels.length) {
        list.innerHTML = '<div class="glass-card"><p class="empty-hint">还没有隧道。点击右上角「新建隧道」开始。</p></div>';
        return;
      }
      list.innerHTML = data.tunnels.map((t) => tunnelCard(t)).join("");
      // 绑定动作
      data.tunnels.forEach((t) => {
        const card = document.querySelector(`[data-tunnel-id="${t.id}"]`);
        if (!card) return;
        card.querySelector(".act-toggle").addEventListener("click", () => toggleTunnel(t));
        card.querySelector(".act-edit").addEventListener("click", () => openTunnelModal(t));
        card.querySelector(".act-del").addEventListener("click", () => deleteTunnel(t));
      });
    } catch (e) { /* ignore */ }
  }

  function tunnelCard(t) {
    return `
      <div class="glass-card tunnel-card" data-tunnel-id="${t.id}">
        <span class="dot ${t.state}" title="${stateText[t.state] || t.state}"></span>
        <div class="tunnel-main">
          <div class="tunnel-name">${esc(t.name)}
            <span class="tag">${esc(t.type.toUpperCase())}</span>
            <span class="tag ${t.enabled ? "" : "off"}">${t.enabled ? "已启用" : "已禁用"}</span>
          </div>
          <div class="tunnel-meta">
            ${esc(t.server_addr + ":" + t.server_port)} → ${esc(t.local_ip + ":" + t.local_port)}
            ${t.remote_port ? " · 远程端口 " + t.remote_port : ""}
            ${t.custom_domains && t.custom_domains.length ? " · " + esc(t.custom_domains.join(", ")) : ""}
            ${t.subdomain ? " · 子域 " + esc(t.subdomain) : ""}
            · PID ${t.pid || "-"} · ${stateText[t.state] || t.state}
          </div>
        </div>
        <div class="tunnel-actions">
          <button class="glass-btn act-toggle">${t.enabled ? "停止" : "启动"}</button>
          <button class="glass-btn subtle act-edit">编辑</button>
          <button class="glass-btn subtle act-del">删除</button>
        </div>
      </div>`;
  }

  async function toggleTunnel(t) {
    try {
      await api(`/api/tunnels/${t.id}/${t.enabled ? "stop" : "start"}`, { method: "POST" });
      toast(t.enabled ? "隧道已停止" : "隧道已启动");
      loadTunnels(); refreshStatus();
    } catch (e) { toast("操作失败: " + e.message); }
  }

  async function deleteTunnel(t) {
    if (!confirm(`确定删除隧道「${t.name}」？此操作不可恢复。`)) return;
    try {
      await api(`/api/tunnels/${t.id}`, { method: "DELETE" });
      toast("隧道已删除");
      loadTunnels(); refreshStatus();
    } catch (e) { toast("删除失败: " + e.message); }
  }

  // 隧道弹窗
  const modal = $("#tunnel-modal");
  function setFormVisible(type) {
    modal.querySelectorAll("[data-for]").forEach((row) => {
      const types = row.dataset.for.split(",");
      row.style.display = types.includes(type) ? "" : "none";
    });
  }
  function openTunnelModal(t) {
    $("#tunnel-modal-title").textContent = t ? "编辑隧道" : "新建隧道";
    $("#tunnel-modal-error").classList.add("hidden");
    $("#t-id").value = t ? t.id : "";
    $("#t-name").value = t ? t.name : "";
    $("#t-type").value = t ? t.type : "tcp";
    $("#t-addr").value = t ? t.server_addr : "";
    $("#t-sport").value = t ? t.server_port : 7000;
    $("#t-authtoken").value = ""; // 安全: 不回显
    $("#t-lip").value = t ? t.local_ip : "127.0.0.1";
    $("#t-lport").value = t ? t.local_port : "";
    $("#t-rport").value = t && t.remote_port ? t.remote_port : "";
    $("#t-domains").value = t && t.custom_domains ? t.custom_domains.join(",") : "";
    $("#t-subdomain").value = t && t.subdomain ? t.subdomain : "";
    $("#t-enabled").checked = t ? t.enabled : true;
    $("#t-restart").checked = t ? t.auto_restart : true;
    setFormVisible($("#t-type").value);
    modal.classList.remove("hidden");
  }
  $("#tunnel-add-btn").addEventListener("click", () => openTunnelModal(null));
  $("#tunnel-modal-close").addEventListener("click", () => modal.classList.add("hidden"));
  $("#t-type").addEventListener("change", () => setFormVisible($("#t-type").value));

  $("#tunnel-save").addEventListener("click", async () => {
    const id = $("#t-id").value;
    const body = {
      name: $("#t-name").value.trim(),
      type: $("#t-type").value,
      server_addr: $("#t-addr").value.trim(),
      server_port: parseInt($("#t-sport").value) || 7000,
      local_ip: $("#t-lip").value.trim() || "127.0.0.1",
      local_port: parseInt($("#t-lport").value) || 0,
      enabled: $("#t-enabled").checked,
      auto_restart: $("#t-restart").checked,
      node: $("#t-addr").value.trim(),
    };
    const rp = parseInt($("#t-rport").value);
    if (rp) body.remote_port = rp;
    const doms = $("#t-domains").value.split(",").map((s) => s.trim()).filter(Boolean);
    if (doms.length) body.custom_domains = doms;
    const sub = $("#t-subdomain").value.trim();
    if (sub) body.subdomain = sub;
    const at = $("#t-authtoken").value;
    if (at) body.auth_token = at;

    const errEl = $("#tunnel-modal-error");
    try {
      if (id) await api(`/api/tunnels/${id}`, { method: "PUT", body });
      else await api("/api/tunnels", { method: "POST", body });
      modal.classList.add("hidden");
      toast("隧道已保存");
      loadTunnels(); refreshStatus();
    } catch (e) {
      errEl.textContent = e.message;
      errEl.classList.remove("hidden");
    }
  });

  // ---------- 日志 ----------

  function logLineEl(l) {
    const div = document.createElement("div");
    div.className = "log-line l-" + (l.l || "info");
    const t = document.createElement("span"); t.className = "log-t"; t.textContent = l.t;
    const s = document.createElement("span"); s.className = "log-src"; s.textContent = "[" + l.s + "]";
    const d = document.createElement("span"); d.className = "log-msg"; d.textContent = l.d;
    div.append(t, s, d);
    return div;
  }

  async function initLogs() {
    try {
      const data = await api("/api/logs");
      const view = $("#log-view");
      view.innerHTML = "";
      data.logs.forEach((l) => view.appendChild(logLineEl(l)));
      scrollLog();
    } catch (e) { /* ignore */ }
  }

  function scrollLog() {
    if ($("#log-autoscroll").checked) {
      const v = $("#log-view");
      v.scrollTop = v.scrollHeight;
    }
  }

  $("#log-clear").addEventListener("click", async () => {
    try {
      await api("/api/logs", { method: "DELETE" });
      $("#log-view").innerHTML = "";
    } catch (e) { toast("清空失败: " + e.message); }
  });

  // ---------- 设置 ----------

  async function loadSettings() {
    try {
      const c = await api("/api/config");
      $("#set-port").value = c.webui_port;
      $("#set-host").value = c.webui_host;
      $("#set-update").value = c.update_interval;
      $("#set-rmgmt").checked = c.remote_management;
    } catch (e) { /* ignore */ }
  }

  $("#set-save").addEventListener("click", async () => {
    const body = {
      webui_port: parseInt($("#set-port").value) || 0,
      webui_host: $("#set-host").value.trim() || "0.0.0.0",
      update_interval: parseInt($("#set-update").value) || -1,
      remote_management: $("#set-rmgmt").checked,
    };
    const token = $("#set-token").value;
    if (token) body.token = token;
    const wp = $("#set-webui-pass").value;
    if (wp) body.webui_pass = wp;
    const rp = $("#set-rmgmt-pass").value;
    if (rp) body.remote_mgmt_pass = rp;
    try {
      await api("/api/config", { method: "POST", body });
      $("#set-token").value = ""; $("#set-webui-pass").value = ""; $("#set-rmgmt-pass").value = "";
      toast("设置已保存");
    } catch (e) { toast("保存失败: " + e.message); }
  });

  $("#svc-shutdown").addEventListener("click", async () => {
    if (!confirm("确定关闭 natfrpd 服务？所有隧道将停止。")) return;
    try {
      await api("/api/shutdown", { method: "POST" });
      toast("服务正在关闭…");
    } catch (e) { toast("关闭失败: " + e.message); }
  });

  // ---------- WebSocket 实时推送 ----------

  function openWs() {
    closeWs();
    if (!state.token) return;
    const proto = location.protocol === "https:" ? "wss" : "ws";
    const ws = new WebSocket(`${proto}://${location.host}/api/ws?token=${encodeURIComponent(state.token)}`);
    state.ws = ws;
    ws.onopen = () => { state.wsAlive = true; };
    ws.onmessage = (ev) => {
      let msg;
      try { msg = JSON.parse(ev.data); } catch (e) { return; }
      if (msg.type === "log") {
        // 日志页存在时持续追加（切页后回来也重新拉取）
        if (state.page === "logs" || $("#log-view").childElementCount) {
          $("#log-view").appendChild(logLineEl(msg.log));
          // 限制 DOM 节点数
          const view = $("#log-view");
          while (view.childElementCount > 2000) view.removeChild(view.firstChild);
          scrollLog();
        }
      } else if (msg.type === "status") {
        if (state.page === "overview") refreshStatus();
        if (state.page === "tunnels") loadTunnels();
      }
    };
    ws.onclose = () => {
      state.wsAlive = false;
      if (state.token) setTimeout(() => { if (state.token) openWs(); }, 3000);
    };
    ws.onerror = () => ws.close();
  }

  function closeWs() {
    if (state.ws) { try { state.ws.close(); } catch (e) { /* ignore */ } state.ws = null; }
  }

  // 进入日志页时初始化
  const logsNav = document.querySelector('[data-page="logs"]');
  if (logsNav) logsNav.addEventListener("click", initLogs);

  function esc(s) {
    return String(s == null ? "" : s).replace(/[&<>"']/g, (c) => ({
      "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
    }[c]));
  }

  // 启动: 检查是否已有会话
  (async function boot() {
    if (state.token) {
      try {
        await api("/api/status");
        showApp();
        return;
      } catch (e) { /* token 失效，走登录 */ }
    }
    // 未登录: 检查是否需要引导设置密码
    try {
      await api("/api/login", { method: "POST", body: { password: "" } }).catch((e) => e);
    } catch (e) { /* ignore */ }
    $("#auth-layer").classList.remove("hidden");
  })();
})();
