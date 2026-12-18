'use strict';
'require view';
'require form';
'require fs';
'require uci';
'require poll';
'require ui';

/*
 * SakuraFrp 内网穿透 —— LuCI 页面
 *
 * 表单字段由 LuCI 的 uci 模块负责落盘；页面额外做两件事：
 *   1. 调用 /usr/bin/natfrpctl 读取运行状态，并展示 WebUI 一键入口；
 *   2. 「保存并应用」时调用 natfrpctl apply，把配置交给守护进程并让服务生效。
 */

/* 写入口白名单脚本。rpcd 的 file ACL 只认「文件 + exec」分不了实参，直接把
   /usr/bin/natfrpctl 授权出去，有写权限的会话就能跑 `relay` —— 那是个永不退出
   的监听进程，会把 rpcd 的 worker 一直占住。relay 只由 procd/root 调 natfrpctl。 */
var CTL = '/usr/bin/natfrpctl-web';
/* 只读入口：status 不含口令，因此只读账号也能安全轮询 */
var CTL_RO = '/usr/bin/natfrpctl-status';
var REMOTE_URL = 'https://www.natfrp.com/remote/v2';
/* 状态轮询间隔。status 会 fork pidof/uci，5 秒一轮在小内存设备上过于频繁 */
var POLL_INTERVAL = 15;

/*
 * hero 样式内联下发，避免额外请求与主题缓存问题。
 * 颜色全部走半透明灰阶，深色/浅色主题下都能自适应。
 */
var HERO_CSS = [
	'.nf-hero{border:1px solid rgba(127,127,127,.25);border-radius:12px;background:rgba(127,127,127,.06);',
		'padding:12px 14px;margin:0 0 1rem;display:flex;flex-direction:column;gap:8px}',
	'.nf-hero-body{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap}',
	'.nf-hero-head{display:flex;align-items:center;gap:8px;flex-wrap:wrap;min-height:24px}',
	'.nf-dot{width:8px;height:8px;border-radius:50%;background:#b3261e;flex:0 0 auto}',
	'.nf-hero.is-run .nf-dot{background:#0a7d33;box-shadow:0 0 0 4px rgba(10,125,51,.14)}',
	'.nf-state{font-size:1.0625rem;font-weight:600;line-height:1.2}',
	'.nf-meta{font-size:.8125rem;opacity:.65}',
	'.nf-chip{font-size:.75rem;line-height:1.6;padding:0 8px;border-radius:999px;background:rgba(127,127,127,.15);white-space:nowrap}',
	'.nf-hero-actions{display:flex;gap:8px;flex-wrap:wrap}',
	/* 固定最小宽度，文案切换（复制 -> 已复制）时按钮不会伸缩，避免布局抖动 */
	'.nf-hero-actions>.nf-btn{min-width:7.5rem;text-align:center}',
	'.nf-btn.nf-ok{color:#0a7d33;border-color:rgba(10,125,51,.5)}',
	'.nf-btn.nf-bad{color:#b3261e;border-color:rgba(179,38,30,.5)}',
	'.nf-cert{padding:0 8px;font-size:.8125rem;line-height:1.5;min-height:0;height:auto;align-self:center}',
	'.nf-hero-foot{display:flex;align-items:center;gap:4px 10px;flex-wrap:wrap;font-size:.8125rem;opacity:.85}',
	'.nf-hero-foot .nf-hint{opacity:.8}',
	'.nf-hero code{background:rgba(127,127,127,.16);border-radius:6px;padding:1px 6px;font-size:.8125rem;word-break:break-all}',
	'@media(max-width:600px){',
		'.nf-hero{padding:10px 12px;gap:10px}',
		'.nf-hero-body{flex-direction:column;align-items:stretch;gap:10px}',
		'.nf-hero-actions{width:100%}',
		'.nf-hero-actions>.nf-btn{flex:1 1 0;text-align:center;padding-left:0;padding-right:0}',
		'.nf-hero-head{justify-content:flex-start}',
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

/* 统一「exec -> 取 stdout -> 解析 JSON」，失败或非法 JSON 一律 null */
function execJson(path, args) {
	return fs.exec(path, args).then(function (res) {
		return parseJson(res ? String(res.stdout || '').trim() : '');
	});
}

/* 分清「没权限」和「rpcd 还没准备好」：前者重试毫无意义，白多 fork 一次 */
function isDenied(err) {
	/* PERMISSION_DENIED = 6。文案是 _() 翻译过的，数字码在 rpc.js 的格式串里不变 */
	return ubusCode(err) === 6 ||
		/permission|denied|acl/i.test(String((err && err.message) || err || ''));
}

/*
 * rpc.js 抛出的错误只有 name/message，没有结构化的 code 字段（见 rpc.js 的
 * L.raise('RPCError', '… failed with ubus code %d: %s')）。格式串本身不翻译，
 * 后面的状态文案会被 _() 翻译，所以从 message 里抠数字码比匹配文案可靠。
 */
function ubusCode(err) {
	var m = /ubus code (\d+)/i.exec(String((err && err.message) || err || ''));
	return m ? parseInt(m[1], 10) : null;
}

function readStatus() {
	return execJson(CTL_RO, [ 'status' ]).catch(function () {
		return null;
	});
}

/*
 * 口令单独取：status 不返回明文，只读会话拿不到 secrets，此时页面隐藏口令而不是报错。
 * 返回带状态标记的对象，让调用方区分三类结果：
 *   { data }        成功
 *   { denied: true} 无权限（不必再试）
 *   { retryable:true } 瞬时失败（rpcd 还没准备好），下次轮询可以重试
 *   { error }       后端明确报错（如 config.json 损坏），重试无意义
 */
function fetchSecrets(attempt) {
	var n = attempt || 0;

	/* 首次打开页面时 rpcd 可能还没准备好，失败一次再重试，避免误显示“需要写权限” */
	var retry = function () {
		if (n >= 1)
			return Promise.resolve({ retryable: true });
		return new Promise(function (r) { setTimeout(r, 700); })
			.then(function () { return fetchSecrets(n + 1); });
	};

	return execJson(CTL, [ 'secrets' ]).then(function (data) {
		if (data && data.ok === true)
			return { data: data };
		if (data && data.ok === false)
			return { error: data.error || '' };
		return retry();
	}).catch(function (err) {
		/* 只读会话拿不到 secrets 是正常情况，别白等 700ms 再 fork 一次 */
		return isDenied(err) ? { denied: true } : retry();
	});
}

function applySettings(forceRestart) {
	return execJson(CTL, forceRestart ? [ 'apply', '--restart' ] : [ 'apply' ]).then(function (data) {
		if (!data || data.ok !== true)
			throw new Error((data && data.error) || _('守护进程没有接受这次配置'));
		return data;
	});
}

/*
 * 按钮上的瞬时反馈：直接改按钮文案，不走全局通知条。
 * 全局通知插在页面顶部，连点会叠出多条并把内容顶下去。
 */
function flashButton(btn, text, tone, ms) {
	if (!btn)
		return;

	if (btn.nfLabel == null)
		btn.nfLabel = btn.textContent;

	var label = btn.nfLabel;

	btn.textContent = text;
	btn.classList.remove('nf-ok', 'nf-bad');
	if (tone)
		btn.classList.add(tone);

	if (btn.nfTimer)
		clearTimeout(btn.nfTimer);

	btn.nfTimer = setTimeout(function () {
		btn.textContent = label;
		btn.classList.remove('nf-ok', 'nf-bad');
		btn.nfTimer = null;
	}, ms || 1600);
}

/*
 * LuCI 一般通过 HTTP 访问，navigator.clipboard 在非安全上下文里不可用，
 * 因此保留 execCommand 回退。
 */
function copyText(text) {
	if (navigator.clipboard && window.isSecureContext)
		return navigator.clipboard.writeText(text);

	return new Promise(function (resolve, reject) {
		var ta = E('textarea', { 'style': 'position:fixed;left:-9999px;top:0' }, [ text ]);
		document.body.appendChild(ta);
		ta.select();
		var ok = false;
		try {
			ok = document.execCommand('copy');
		}
		catch (e) {
			ok = false;
		}
		document.body.removeChild(ta);
		return ok ? resolve() : reject(new Error('copy failed'));
	});
}

return view.extend({
	load: function () {
		return Promise.all([ readStatus(), uci.load('natfrp') ]);
	},

	render: function (data) {
		var status = (data && data[0]) || null;
		var secrets = this.secrets || null;
		var view = this;
		var m, s, o;

		/* 待写入的明文凭据一律绕开 uci，保存时经 natfrpctl 直接落 /etc/natfrp。
		   只读 LuCI 账号对整个 natfrp 包有 uci 读权限，落进 uci 就等于泄露。 */
		this.pendingToken = null;
		this.pendingWebuiPass = null;
		this.pendingRemotePass = null;
		this.secretsRetryable = false;

		m = new form.Map('natfrp', _('SakuraFrp 内网穿透'),
			_('填写访问密钥后即可在服务端管理隧道；远程管理与 WebUI 需要额外设置密码。'));

		s = m.section(form.NamedSection, 'main', 'natfrp');
		s.anonymous = true;
		s.addremove = false;

		o = s.option(form.Flag, 'enabled', _('启用服务'),
			_('开机自启，并在保存后立即启动或停止守护进程。'));
		o.rmempty = false;
		o.default = '0';

		o = s.option(form.Value, 'token', _('访问密钥'),
			_('在服务端控制台的访问密钥页面获取。留空表示保持现有密钥不变。') +
			'<br/>' + _('密钥直接写入 /etc/natfrp/config.json，不经过 uci。'));
		o.password = true;
		o.rmempty = true;
		o.placeholder = _('留空则不修改');
		/* 不写 uci：否则密钥会在保存到 apply 之间以明文留在 /etc/config/natfrp，
		   而只读 LuCI 账号对 natfrp 有 uci 读权限。改为保存时调用 natfrpctl set-token。 */
		o.cfgvalue = function () { return ''; };
		o.write = function (section_id, value) {
			view.pendingToken = (value || '').trim();
		};
		/* 留空时 LuCI 走 remove()：置空即可。真要清除密钥请用卡片上的「清除访问密钥」。 */
		o.remove = function () { view.pendingToken = ''; };

		o = s.option(form.Flag, 'remote_mgmt', _('启用远程管理'),
			_('允许在服务端网页远程操作路由器上的启动器。'));
		o.rmempty = false;
		o.default = '0';

		o = s.option(form.Value, 'remote_mgmt_pass', _('E2E 密码'),
			_('至少 8 个字符。留空则首次启用时自动生成随机密码，已有密码时保持不变。') +
			'<br/>' + _('口令经 natfrpctl set-pass 直接写 /etc/natfrp，不落 UCI；当前口令见上方卡片。'));
		o.password = true;
		o.rmempty = true;
		o.depends('remote_mgmt', '1');
		/* 明文绝不进 uci：只读 LuCI 账号对整个 natfrp 包有 uci 读权限 */
		o.cfgvalue = function () { return ''; };
		o.write = function (section_id, value) {
			view.pendingRemotePass = (value || '').trim();
		};
		o.remove = function () { /* 留空＝不修改，也不允许被 unset 掉 */ };
		o.placeholder = _('至少 8 个字符');
		o.validate = function (section_id, value) {
			if (!value)
				return true;
			return (value.length >= 8) || _('密码至少需要 8 个字符');
		};

		o = s.option(form.Flag, 'remote_allow_config', _('允许远程修改配置'),
			_('远程管理连接建立后，是否允许从服务端网页改写本机启动器配置。默认关闭；上游 E2E 密钥派生较弱，开启后请确保密码足够强。'));
		o.rmempty = false;
		o.default = '0';
		o.depends('remote_mgmt', '1');
		o.retain = true;

		o = s.option(form.Flag, 'remote_allow_update', _('允许远程触发更新'),
			_('远程管理连接建立后，是否允许从服务端网页触发本机启动器更新。默认关闭。'));
		o.rmempty = false;
		o.default = '0';
		o.depends('remote_mgmt', '1');
		o.retain = true;

		o = s.option(form.Flag, 'webui', _('启用 WebUI'),
			_('在本机启动启动器自带的图形界面，可独立于服务端使用。'));
		o.rmempty = false;
		o = s.option(form.Flag, 'webui_tls', _('使用 TLS（HTTPS）'),
			_('默认开启：自签名证书，可在下方「下载证书」导入信任。关闭后页面以明文 HTTP 提供，' +
				'口令与登录过程都不加密，仅建议在可信内网使用。'));
		o.rmempty = false;
		o.default = '1';
		o.depends('webui', '1');
		o.retain = true;
		var tlsOpt = o;

		o = s.option(form.Value, 'webui_port', _('监听端口'));
		o.default = '4101';
		o.rmempty = true;
		o.depends('webui', '1');
		o.retain = true;
		o.placeholder = '4101';
		o.validate = function (section_id, value) {
			if (!value)
				return true;
			if (!/^\d+$/.test(value))
				return _('端口必须是数字');
			var port = parseInt(value, 10);
			if (port < 1 || port > 65535)
				return _('端口范围是 1-65535');

			/* 关闭 TLS 时，明文入口与守护进程各占一个端口（后者的内部端口是 port+1000），
			   端口太小时偏移量无处可用，两者会抢同一端口。
			   必须读表单里「当前」的 TLS 开关：用户可能同一次提交里关掉 TLS 又改端口，
			   只看 uci 里的旧值会放行，直到 apply 才被后端拒绝。 */
			var tls = (tlsOpt && tlsOpt.getUIElement && tlsOpt.getUIElement(section_id))
				? tlsOpt.formvalue(section_id)
				: (uci.get('natfrp', 'main', 'webui_tls') || '1');
			if (tls === '0' && port <= 1000)
				return _('关闭 TLS 时端口需大于 1000（1000 以内没有空间让守护进程避开明文入口）');
			return true;
		};

		o = s.option(form.Value, 'webui_host', _('监听地址'),
			_('填 0.0.0.0 表示所有网卡（LAN）都可访问；也可填具体网卡地址。'));
		o.default = '0.0.0.0';
		o.rmempty = true;
		o.depends('webui', '1');
		o.placeholder = '0.0.0.0';
		o.retain = true;

		o = s.option(form.Value, 'webui_cert_name', _('证书固定域名'),
			_('可选：给自签名证书额外写一个域名 SAN。通配监听时证书会包含当前所有私网地址，'
			+ 'LAN 地址一变就要重新导证书；填上这个域名（需自己在 DNS 里指向路由器）就能一直用域名访问。'));
		o.rmempty = true;
		o.depends('webui', '1');
		o.depends('webui_tls', '1');
		o.retain = true;
		o.placeholder = 'frp.home.lan';
		o.validate = function (section_id, value) {
			if (!value)
				return true;
			if (!/^[A-Za-z0-9]([A-Za-z0-9-]{0,62}[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]{0,62}[A-Za-z0-9])?)*$/.test(value)
				|| value.length > 253)
				return _('只能是合法域名（字母、数字、连字符，用点分隔）');
			return true;
		};

		o = s.option(form.Value, 'webui_pass', _('连接密码'),
			_('打开 WebUI 时需要输入，至少 8 个字符。留空则首次启用时自动生成随机密码，已有密码时保持不变。') +
			'<br/>' + _('口令经 natfrpctl set-pass 直接写 config.json，不落 UCI；当前口令见上方卡片。'));
		o.password = true;
		o.rmempty = true;
		o.depends('webui', '1');
		o.cfgvalue = function () { return ''; };
		o.write = function (section_id, value) {
			view.pendingWebuiPass = (value || '').trim();
		};
		o.remove = function () { /* 留空＝保持不变 */ };
		o.placeholder = _('至少 8 个字符');
		o.validate = function (section_id, value) {
			if (!value)
				return true;
			return (value.length >= 8) || _('密码至少需要 8 个字符');
		};

		o = s.option(form.Value, 'auto_start_tunnels', _('自动启动隧道'),
			_('填隧道 ID，多个用逗号分隔；守护进程启动后会自动启用这些隧道。') +
			'<br/>' + _('新建或修改隧道请到 ') +
			'<a href="https://www.natfrp.com/" target="_blank" rel="noopener noreferrer">natfrp.com 隧道列表</a>' +
			_('，或使用 ') +
			'<a href="https://www.natfrp.com/remote/v2" target="_blank" rel="noopener noreferrer">远程管理</a>' +
			_('。'));
		o.rmempty = true;
		o.placeholder = _('例如 12345678');

		o = s.option(form.Flag, 'check_update', _('自动检查更新'),
			_('每周检查一次启动器更新，下载更新会占用路由器存储空间。'));
		o.rmempty = true;
		o.depends('webui', '1');
		o.retain = true;

		var card = this.renderCard();

		this.updateCard(status, secrets);

		var self = this;
		/* 口令单独取：拿到后缓存，轮询时继续复用，避免每轮都 fork 进程 */
		this.loadSecrets();

		poll.add(function () {
			/* 标签页不可见时没必要每 15 秒 fork 一次 rpcd + uci show，切回来会立刻刷新 */
			if (document.hidden)
				return Promise.resolve();
			return self.refresh();
		}, POLL_INTERVAL);

		document.addEventListener('visibilitychange', function () {
			if (!document.hidden)
				self.refresh();
		});

		/* form.Map.render() 返回 Promise，需要等表单节点就绪后再和状态卡拼装 */
		return Promise.resolve(m.render()).then(function (formNode) {
			return E('div', {}, [ E('style', { 'type': 'text/css' }, [ HERO_CSS ]), card, formNode ]);
		});
	},

	/* 顶部 hero：状态摘要 + WebUI 一键入口。窄屏自动改为单列、按钮等分整行。 */
	renderCard: function () {
		this.dotEl = E('span', { 'class': 'nf-dot' });
		this.stateEl = E('span', { 'class': 'nf-state' }, _('读取中…'));
		this.pidEl = E('span', { 'class': 'nf-meta' });
		this.verEl = E('span', { 'class': 'nf-chip' }, '—');
		this.bootEl = E('span', { 'class': 'nf-chip' }, '—');
		this.passEl = E('code', {}, '—');
		this.hintEl = E('span', { 'class': 'nf-hint' }, '');

		this.webuiBtn = E('a', {
			'class': 'btn cbi-button cbi-button-action nf-btn',
			'href': '#',
			'target': '_blank',
			'rel': 'noopener noreferrer'
		}, [ _('打开 WebUI') ]);

		this.copyBtn = E('button', {
			'class': 'btn cbi-button nf-btn',
			'type': 'button',
			'click': ui.createHandlerFn(this, function () {
				var self = this;
				var pass = this.passEl ? this.passEl.textContent : '';
				if (!pass || pass === '—')
					return;

				return copyText(pass).then(function () {
					flashButton(self.copyBtn, _('✓ 已复制'), 'nf-ok', 1600);
				}).catch(function () {
					flashButton(self.copyBtn, _('复制失败'), 'nf-bad', 2000);
				});
			})
		}, [ _('复制连接密码') ]);

		/* set-token --clear 以前只有后端实现了，页面没有入口，想注销密钥只能进 SSH */
		this.clearBtn = E('button', {
			'class': 'btn cbi-button nf-btn',
			'type': 'button',
			'title': _('清空后本机不再持有访问密钥，所有隧道会断开'),
			'click': ui.createHandlerFn(this, function () {
				return ui.showModal(_('确认清除访问密钥？'), [
					E('p', {}, _('本机 /etc/natfrp/config.json 里的密钥将被清空，正在运行的隧道会断开。此操作不可撤销。')),
					E('div', { 'class': 'right' }, [
						E('button', { 'class': 'btn cbi-button', 'click': ui.hideModal }, _('取消')),
						E('button', {
							'class': 'btn cbi-button cbi-button-negative',
							'click': ui.createHandlerFn(this, function () {
								ui.hideModal();
								return execJson(CTL, [ 'set-token', '--clear' ]).then(function (data) {
									if (!data || data.ok !== true)
										throw new Error((data && data.error) || _('清除失败'));
									return applySettings(true);
								}).then(function () {
									window.location.reload();
								}).catch(function (err) {
									ui.addNotification(null, E('p', _('清除访问密钥失败：%s')
										.format(err && err.message ? err.message : err)), 'error');
								});
							})
						}, _('确认清除'))
					])
				]);
			})
		}, [ _('清除访问密钥') ]);

		this.certBtn = E('button', {
			'class': 'btn cbi-button nf-cert',
			'type': 'button',
			'title': _('Windows：双击证书 → 安装到「受信任的根证书颁发机构」；Android/iOS：在系统设置里安装为 CA 证书'),
			'click': ui.createHandlerFn(this, function () {
				var self = this;

				return execJson(CTL, [ 'webui-cert' ]).then(function (data) {
					if (!data || data.ok !== true || !data.pem)
						throw new Error((data && data.error) || _('读取证书失败'));

					var blob = new Blob([ data.pem ], { 'type': 'application/x-x509-ca-cert' });
					var url = URL.createObjectURL(blob);
					var a = E('a', { 'href': url, 'download': 'natfrp-webui.crt' });
					document.body.appendChild(a);
					a.click();
					document.body.removeChild(a);
					setTimeout(function () { URL.revokeObjectURL(url); }, 5000);

					flashButton(self.certBtn, _('已下载'), 'nf-ok', 1600);
				}).catch(function () {
					flashButton(self.certBtn, _('下载失败'), 'nf-bad', 2000);
				});
			})
		}, [ _('下载证书') ]);

		var head = E('div', { 'class': 'nf-hero-head' }, [
			this.dotEl,
			this.stateEl,
			this.pidEl,
			this.verEl,
			this.bootEl
		]);

		var body = E('div', { 'class': 'nf-hero-body' }, [
			head,
			E('div', { 'class': 'nf-hero-actions' }, [ this.webuiBtn, this.copyBtn, this.clearBtn ])
		]);

		var foot = E('div', { 'class': 'nf-hero-foot' }, [
			E('span', {}, [ _('连接密码'), '：', this.passEl ]),
			this.certBtn,
			this.hintEl
		]);

		/* 远程管理（natfrp 远程连接）用的口令，启用远程管理时才有意义 */
		this.remotePassEl = E('code', {}, '—');

		this.remoteCopyBtn = E('button', {
			'class': 'btn cbi-button nf-cert',
			'type': 'button',
			'click': ui.createHandlerFn(this, function () {
				var self = this;
				var pass = this.remotePassEl ? this.remotePassEl.textContent : '';
				if (!pass || pass === '—')
					return;
				return copyText(pass).then(function () {
					flashButton(self.remoteCopyBtn, _('✓ 已复制'), 'nf-ok', 1600);
				}).catch(function () {
					flashButton(self.remoteCopyBtn, _('复制失败'), 'nf-bad', 2000);
				});
			})
		}, [ _('复制') ]);

		this.remoteRow = E('div', { 'class': 'nf-hero-foot nf-remote', 'style': 'display:none' }, [
			E('span', {}, [ _('远程管理密码'), '：', this.remotePassEl ]),
			this.remoteCopyBtn
		]);

		this.cfgErrEl = E('div', { 'class': 'nf-hero-foot', 'style': 'display:none;color:#b3261e' }, '');

		this.heroEl = E('div', { 'class': 'nf-hero', 'id': 'natfrp-card' },
			[ this.cfgErrEl, body, foot, this.remoteRow ]);

		return this.heroEl;
	},

	updateCard: function (st, sec) {
		if (st)
			this.lastStatus = st;
		if (!this.heroEl)
			return;

		var running = !!(st && st.running);
		var webui = (st && st.webui) || {};
		var remote = (st && st.remote) || {};
		var secretsOk = (sec !== null && sec !== undefined);

		var port = parseInt(webui.port, 10) || 0;
		var password = (sec && sec.webui_pass) || '';
		var webuiReady = !!(webui.enabled && port > 0);
		var remoteReady = !!(remote.enabled && remote.keyed);

		/* IPv6 字面量必须加方括号才能拼成合法 URL */
		var hostPart = window.location.hostname;
		if (hostPart.indexOf(':') >= 0 && hostPart.charAt(0) !== '[')
			hostPart = '[' + hostPart + ']';

		var localUrl = webuiReady
			? ((webui.tls === false ? 'http' : 'https') + '://' + hostPart + ':' + port + '/')
			: null;

		if (running)
			this.heroEl.classList.add('is-run');
		else
			this.heroEl.classList.remove('is-run');

		this.stateEl.textContent = running ? _('运行中') : _('已停止');
		this.pidEl.textContent = (st && st.pid) ? ('PID ' + st.pid) : '';
		this.verEl.textContent = (st && st.version) ? ('v' + st.version) : _('版本未知');
		this.bootEl.textContent = (st && st.enabled) ? _('开机自启') : _('未开机自启');
		if (st && st.config_error) {
			this.cfgErrEl.style.display = '';
			this.cfgErrEl.textContent = _('配置文件读取失败：%s').format(st.config_error);
		}
		else {
			this.cfgErrEl.style.display = 'none';
			this.cfgErrEl.textContent = '';
		}

		/* 拿不到口令可能是权限不足，也可能是 config.json 损坏，提示要区分 */
		var secretsHint = (st && st.config_error) ? _('配置文件读取失败') : _('需要写权限');

		if (!secretsOk)
			this.passEl.textContent = secretsHint;
		else
			this.passEl.textContent = password || _('未设置');

		/* 主入口自动选目标：远程管理配好就走 natfrp 的远程页面，
		   否则打开本机 WebUI；都没配好时置灰。 */
		var target = remoteReady ? REMOTE_URL : localUrl;

		this.webuiBtn.textContent = remoteReady ? _('打开远程管理') : _('打开 WebUI');
		if (target) {
			this.webuiBtn.setAttribute('href', target);
			this.webuiBtn.setAttribute('title', target);
			this.webuiBtn.removeAttribute('aria-disabled');
			this.webuiBtn.style.pointerEvents = '';
			this.webuiBtn.style.opacity = '';
		}
		else {
			this.webuiBtn.setAttribute('href', '#');
			this.webuiBtn.removeAttribute('title');
			this.webuiBtn.setAttribute('aria-disabled', 'true');
			this.webuiBtn.style.pointerEvents = 'none';
			this.webuiBtn.style.opacity = '.5';
		}

		if (remoteReady) {
			var caps = [];
			if (remote.allow_config === false)
				caps.push(_('禁止改配置'));
			if (remote.allow_update === false)
				caps.push(_('禁止触发更新'));
			/* 关掉再打开远程管理会只剩派生密钥、明文口令丢失：
			   后端已能自动补齐，这里仍要明确告诉用户「必须重新设置一次」 */
			if (remote.pass_mismatch)
				caps.unshift(_('口令与密钥已失配，请重新设置 E2E 密码'));
			this.hintEl.textContent = (running
				? _('跳到 natfrp 远程管理页，用下方的远程管理密码连接。')
				: _('启动器未运行，远程管理需要服务在线。'))
				+ ' ' + _('认证方式：%s。').format(remote.auth_mode || 'nonce')
				+ (caps.length ? ' ' + _('当前已限制：%s。').format(caps.join('、')) : '');
		}
		else if (webuiReady) {
			this.hintEl.textContent = running
				? ((webui.tls === false)
					? _('明文 HTTP，口令不加密，请在可信内网使用。')
					: _('证书已覆盖本机地址（SAN）且有效期 825 天；导入后桌面与 Android 浏览器不再提示，iOS 还需在「关于本机 → 证书信任设置」里启用完全信任。'))
				: _('服务已停止，WebUI 可能无法连接。');
		}
		else {
			this.hintEl.textContent = _('均未配置：启用 WebUI，或启用远程管理并设置 E2E 密码。');
		}

		if (password)
			this.copyBtn.removeAttribute('disabled');
		else
			this.copyBtn.setAttribute('disabled', 'disabled');

		this.certBtn.style.display = (webuiReady && webui.tls !== false) ? '' : 'none';

		/* 没有密钥时不必给清除按钮 */
		this.clearBtn.style.display = (st && st.token_set) ? '' : 'none';

		this.remoteRow.style.display = remote.enabled ? '' : 'none';
		this.remotePassEl.textContent = !secretsOk
			? secretsHint
			: ((sec && sec.remote_pass) || (remote.pass_mismatch
				? _('已失配，重新保存一次即可生成新口令')
				: _('未保存')));
		if (secretsOk && sec && sec.remote_pass)
			this.remoteCopyBtn.removeAttribute('disabled');
		else
			this.remoteCopyBtn.setAttribute('disabled', 'disabled');
	},
	/* 只在口令尚未取到或明确需要刷新时调用 */
	loadSecrets: function () {
		var self = this;
		return fetchSecrets().then(function (res) {
			self.secrets = (res && res.data) || null;
			/* 只有“瞬时失败”才值得在后续轮询里再试；无权限/配置损坏重试只是白 fork */
			self.secretsRetryable = !!(res && res.retryable);
			if (self.lastStatus)
				self.updateCard(self.lastStatus, self.secrets);
			return self.secrets;
		});
	},

	refresh: function () {
		var self = this;
		return readStatus().then(function (st) {
			self.lastStatus = st;
			if (self.secrets === null && self.secretsRetryable)
				return self.loadSecrets().then(function () { return st; });
			self.updateCard(st, self.secrets);
			return st;
		});
	},

	/*
	 * 自己控制「提交 uci -> 同步守护进程配置 -> 刷新页面」的顺序。
	 * 直接复用 ui.changes.apply() 会在提交后自行 reload，可能把我们后面的
	 * natfrpctl apply 打断，导致开关状态和守护进程配置对不上。
	 */
	handleSaveApply: function (ev) {
		var self = this;
		var saveDialogShown = false;

		this.pendingToken = null;
		this.pendingWebuiPass = null;
		this.pendingRemotePass = null;

		return this.handleSave(ev).then(function () {
			/* rpcd 的 uci:apply 在本会话没有待提交内容时返回 NO_DATA(5)，会话没建到
			   savedir 时返回 NOT_FOUND(4)：例如只改了「访问密钥」或口令（都不走 uci）。
			   这不是失败，要放行继续往下走；其余错误码必须中断。 */
			return uci.apply().catch(function (err) {
				var code = ubusCode(err);
				if (code === 4 || code === 5)
					return;
				throw err;
			});
		}, function (err) {
			/* form.Map.save() 失败时自己已经弹过 "Save error" 模态框，
			   末尾不要再叠一条同义通知（同一错误两处提示，用户会以为是两个问题） */
			saveDialogShown = true;
			throw err;
		}).then(function () {
			/* 三个凭据都不经过 uci：密钥→set-token，两个口令→set-pass。
			   任一次写入失败都必须中断，不能假装「已应用」。 */
			var jobs = [];
			var tok = self.pendingToken;
			var wp = self.pendingWebuiPass;
			var rp = self.pendingRemotePass;
			self.pendingToken = self.pendingWebuiPass = self.pendingRemotePass = null;

			if (tok)
				jobs.push(execJson(CTL, [ 'set-token', tok ])
					.then(function (d) { if (!d || d.ok !== true) throw new Error((d && d.error) || _('访问密钥保存失败')); }));
			if (wp)
				jobs.push(execJson(CTL, [ 'set-pass', 'webui', wp ])
					.then(function (d) { if (!d || d.ok !== true) throw new Error((d && d.error) || _('WebUI 口令保存失败')); }));
			if (rp)
				jobs.push(execJson(CTL, [ 'set-pass', 'remote', rp ])
					.then(function (d) { if (!d || d.ok !== true) throw new Error((d && d.error) || _('E2E 口令保存失败')); }));

			self.forceRestart = !!(tok || wp || rp);
			return jobs.length ? Promise.all(jobs) : null;
		}).then(function () {
			/* 只改凭据时 config.json 内容前后一致（新值已写入），必须强制重载 */
			var force = self.forceRestart;
			self.forceRestart = false;
			return applySettings(force);
		}).then(function (res) {
			var restarted = !!(res && res.restarted);
			ui.addNotification(null, E('p', restarted
				? _('配置已应用，服务已重启。')
				: _('配置已更新。')), 'info');

			/* 700ms 根本来不及看清提示就被 reload 冲掉，留足一瞬 */
			setTimeout(function () { window.location.reload(); }, 1800);
		}).catch(function (err) {
			self.forceRestart = false;
			if (saveDialogShown)
				return;
			ui.addNotification(null,
				E('p', _('应用配置失败：%s').format(err && err.message ? err.message : err)), 'error');
		});
	}
});