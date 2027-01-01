'use strict';
'require view';
'require form';
'require fs';
'require uci';
'require poll';
'require ui';

/*
 * SakuraFrp 内网穿透 (Rust 变体) —— LuCI 服务页
 *
 * natfrpd 自带完整的内嵌 WebUI（登录/概览/隧道/日志/设置），本页面只做
 * 服务级管理：运行状态轮询、WebUI 一键入口与基础开关。凭据（token 与两个
 * 口令）在此填写并保存后，init 渲染 config.json 的瞬间就会把它们从 uci
 * 清除（用后即焚，与官方包语义一致）；隧道管理请进内嵌 WebUI。
 *
 * 凭据选项必须挂在 main section 下：init 脚本按 CONFIG_main_* 读取，
 * 单开一个 section 会导致凭据渲染不到 config.json。
 */

/* 只读状态脚本：不含凭据，read-only 会话也能轮询 */
var STATUS = '/usr/bin/natfrpd-status';
/* 重载入口：init 脚本本身（write ACL），页面保存后 restart 生效 */
var INIT = '/etc/init.d/natfrpd';
/* natfrpd-status 会 fork pidof/uci，轮询不宜过密 */
var POLL_INTERVAL = 15;

var HERO_CSS = [
	'.nfd-hero{border:1px solid rgba(127,127,127,.25);border-radius:12px;background:rgba(127,127,127,.06);',
		'padding:12px 14px;margin:0 0 1rem;display:flex;flex-direction:column;gap:8px}',
	'.nfd-hero-body{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap}',
	'.nfd-dot{width:8px;height:8px;border-radius:50%;background:#b3261e;flex:0 0 auto}',
	'.nfd-hero.is-run .nfd-dot{background:#0a7d33;box-shadow:0 0 0 4px rgba(10,125,51,.14)}',
	'.nfd-state{font-size:1.0625rem;font-weight:600;line-height:1.2}',
	'.nfd-meta{font-size:.8125rem;opacity:.65}',
	'.nfd-chip{font-size:.75rem;line-height:1.6;padding:0 8px;border-radius:999px;background:rgba(127,127,127,.15);white-space:nowrap}',
	'.nfd-hero-actions{display:flex;gap:8px;flex-wrap:wrap}',
	'.nfd-hero-actions>.nfd-btn{min-width:7.5rem;text-align:center}',
	'.nfd-hint{font-size:.8125rem;opacity:.8}',
	'@media(max-width:600px){',
		'.nfd-hero{padding:10px 12px;gap:10px}',
		'.nfd-hero-body{flex-direction:column;align-items:stretch;gap:10px}',
		'.nfd-hero-actions{width:100%}',
		'.nfd-hero-actions>.nfd-btn{flex:1 1 0}',
	'}'
].join('');

function parseJson(raw) {
	if (!raw)
		return null;
	try {
		return JSON.parse(raw);
	}
	catch (e) {
		return null;
	}
}

function execJson(path, args) {
	return fs.exec(path, args).then(function (res) {
		return parseJson(res ? String(res.stdout || '').trim() : '');
	});
}

function ubusCode(err) {
	var m = /ubus code (\d+)/i.exec(String((err && err.message) || err || ''));
	return m ? parseInt(m[1], 10) : null;
}

function readStatus() {
	return execJson(STATUS, []).catch(function () {
		return null;
	});
}

/* hero 只在首次渲染时重建 DOM，轮询只更新文本/类名，避免闪烁 */
function renderHero(hero, st) {
	var running = !!(st && st.running);
	var host = (st && st.host) || '0.0.0.0';
	var addr = (host === '0.0.0.0' || host === '[::]' || host === '::')
		? window.location.hostname : host;
	var webuiUrl = 'http://' + addr + ':' + ((st && st.port) || 4102) + '/';

	hero.classList.toggle('is-run', running);

	var state = hero.querySelector('.nfd-state');
	if (state)
		state.textContent = running
			? _('运行中') + (st.pid ? ' (pid ' + st.pid + ')' : '')
			: _('已停止');

	var meta = hero.querySelector('.nfd-meta');
	if (meta)
		meta.textContent = [
			'natfrpd ' + ((st && st.version) || '?'),
			_('服务') + ': ' + (st && st.enabled ? _('已启用') : _('未启用')),
			'WebUI: ' + host + ':' + ((st && st.port) || '?')
		].join(' · ');

	var btn = hero.querySelector('.nfd-open');
	if (btn) {
		btn.href = webuiUrl;
		btn.classList.toggle('nfd-dim', !running);
	}

	var hint = hero.querySelector('.nfd-hint');
	if (hint)
		hint.textContent = running
			? _('隧道管理与实时日志请使用内嵌 WebUI（独立口令）。')
			: _('启用服务并保存后自动拉起；首次使用请在下方填写访问密钥。');
}

return L.view.extend({
	render: function () {
		var self = this;
		var m, s, o;

		m = new form.Map('natfrpd', _('服务设置'));

		s = m.section(form.NamedSection, 'main', 'natfrpd', _('基本设置'));
		s.addremove = false;

		o = s.option(form.Flag, 'enabled', _('启用服务'));
		o.rmempty = false;
		o.default = o.disabled;

		o = s.option(form.Flag, 'webui', _('WebUI 监听'), _('关闭后 natfrpd 仅作为隧道进程运行（端口按 -1 处理）。'));
		o.default = o.enabled;
		o.rmempty = false;

		o = s.option(form.Value, 'webui_port', _('WebUI 端口'),
			_('与官方包错开的默认端口；官方 luci-app-natfrp 使用 4101。'));
		o.datatype = 'port';
		o.placeholder = '4102';
		o.rmempty = true;

		o = s.option(form.Value, 'webui_host', _('WebUI 监听地址'));
		o.placeholder = '0.0.0.0';
		o.datatype = 'ipaddr or hostname';
		o.rmempty = true;

		o = s.option(form.Flag, 'check_update', _('自动检查更新'), _('启用后每 7 天检查一次启动器更新。'));
		o.default = o.disabled;

		o = s.option(form.Flag, 'remote_mgmt', _('远程管理'), _('开启后 natfrpd 接受加密的远程管理通道（需 E2E 口令）。'));
		o.default = o.disabled;

		/* 凭据：密码框，留空不写入（rmempty）。焚掉后 uci 里不再有值，
		   页面 reload 后显示为空，避免误以为能回显旧值。 */
		o = s.option(form.Value, 'token', _('访问密钥'),
			_('SakuraFrp 访问密钥。保存并应用后立即从 uci 清除（用后即焚）。'));
		o.password = true;
		o.rmempty = true;

		o = s.option(form.Value, 'webui_pass', _('WebUI 口令'),
			_('内嵌 WebUI 登录口令（natfrpd 将其迁移为 PBKDF2 哈希存储，最短 8 位）。'));
		o.password = true;
		o.rmempty = true;

		o = s.option(form.Value, 'remote_mgmt_pass', _('远程管理口令'),
			_('经 remote-kdf 派生后写入 config.json，明文同样用后即焚。'));
		o.password = true;
		o.rmempty = true;

		var hero = E('div', { 'class': 'nfd-hero', 'id': 'nfd-hero' }, [
			E('style', { 'type': 'text/css' }, HERO_CSS),
			E('div', { 'class': 'nfd-hero-body' }, [
				E('div', { 'class': 'nfd-hero-head' }, [
					E('span', { 'class': 'nfd-dot' }),
					E('span', { 'class': 'nfd-state' }, _('查询中…')),
					E('span', { 'class': 'nfd-chip' }, 'Rust variant')
				]),
				E('div', { 'class': 'nfd-meta' }, ''),
				E('div', { 'class': 'nfd-hero-actions' }, [
					E('a', {
						'class': 'cbi-button cbi-button-action nfd-btn nfd-open',
						'target': '_blank', 'rel': 'noopener', 'href': '#'
					}, _('打开内嵌 WebUI')),
					E('button', {
						'class': 'cbi-button nfd-btn',
						'click': ui.createHandlerFn(self, 'handleRestart')
					}, _('重启服务'))
				])
			]),
			E('div', { 'class': 'nfd-hint' }, '')
		]);

		poll.add(function () {
			return readStatus().then(function (st) {
				renderHero(hero, st);
			});
		}, POLL_INTERVAL);

		/* 立即渲染一次，不等第一个轮询周期 */
		readStatus().then(function (st) { renderHero(hero, st); });

		return m.render().then(function (nodes) {
			return E([], [ hero, nodes ]);
		});
	},

	handleRestart: function (ev) {
		return fs.exec(INIT, [ 'restart' ]).then(function () {
			ui.addNotification(null, E('p', _('服务已重启。')), 'info');
			/* 重启是异步的，稍后轮询自然刷新状态 */
		}).catch(function (err) {
			ui.addNotification(null,
				E('p', _('重启失败：%s').format((err && err.message) || err)), 'error');
		});
	},

	/*
	 * 自己控制「提交 uci -> restart 服务 -> 刷新页面」的顺序。
	 * 直接复用 ui.changes.apply() 会在提交后自行 reload，可能把 restart 打断，
	 * 导致开关状态和服务配置对不上。
	 */
	handleSaveApply: function (ev) {
		var saveDialogShown = false;

		return this.handleSave(ev).then(function () {
			/* rpcd 的 uci:apply 在本会话没有待提交内容时返回 NO_DATA(5)，
			   没建到 savedir 时返回 NOT_FOUND(4)：都不是失败，放行继续。 */
			return uci.apply().catch(function (err) {
				var code = ubusCode(err);
				if (code === 4 || code === 5)
					return;
				throw err;
			});
		}, function (err) {
			/* form.Map.save() 失败时自己已弹过错误模态框，不再叠加同义通知 */
			saveDialogShown = true;
			throw err;
		}).then(function () {
			/* 凭据由 init 在渲染 config.json 时焚掉；restart 让新配置生效 */
			return fs.exec(INIT, [ 'restart' ]);
		}).then(function () {
			ui.addNotification(null, E('p', _('配置已应用，服务已重启。')), 'info');
			/* 留足一瞬看清提示再 reload（reload 同时会确认 uci apply） */
			setTimeout(function () { window.location.reload(); }, 1800);
		}).catch(function (err) {
			if (saveDialogShown)
				return;
			ui.addNotification(null,
				E('p', _('应用配置失败：%s').format((err && err.message) ? err.message : err)), 'error');
		});
	}
});
