import assert from 'node:assert/strict';
import test from 'node:test';
import {
  detectProxyInputKind,
  emptyProxyForm,
  extractFileBasename,
  matchesMultiTermSearch,
  matchProxyRegion,
  PROXY_REGION_CHIPS,
  proxyFormUrl,
  proxySummary,
} from './codexProxyPresentation';

test('detectProxyInputKind classifies root-path subscription URLs as subscription', () => {
  assert.equal(detectProxyInputKind('https://sub.example.com/'), 'subscription');
  assert.equal(detectProxyInputKind('https://sub.example.com'), 'subscription');
  assert.equal(detectProxyInputKind('http://sub.example.com/'), 'subscription');
  assert.equal(detectProxyInputKind('https://sub.example.com:8443/'), 'subscription');
  assert.equal(detectProxyInputKind('https://sub.example.com/api/v1/subscribe?token=abc'), 'subscription');
  assert.equal(detectProxyInputKind('https://user:pass@sub.example.com/clash.yaml'), 'subscription');
});

test('detectProxyInputKind keeps single proxy endpoints, share links, and multi-line inputs as manual', () => {
  assert.equal(detectProxyInputKind('http://user:pass@1.2.3.4:8080'), 'manual');
  assert.equal(detectProxyInputKind('http://user:pass@proxy.example.com:8080'), 'manual');
  assert.equal(detectProxyInputKind('http://127.0.0.1:7890'), 'manual');
  assert.equal(detectProxyInputKind('http://localhost:7890'), 'manual');
  assert.equal(detectProxyInputKind('http://proxy.example.com:3128'), 'manual');
  assert.equal(detectProxyInputKind('socks5://127.0.0.1:1080'), 'manual');
  assert.equal(detectProxyInputKind('vless://00000000-0000-0000-0000-000000000000@example.com:443#HK'), 'manual');
  assert.equal(detectProxyInputKind('1.2.3.4:8080:user:pass'), 'manual');
  assert.equal(detectProxyInputKind('https://sub1.example.com/\nhttps://sub2.example.com/'), 'manual');
  assert.equal(detectProxyInputKind('proxies:\n  - name: HK\n'), 'manual');
  assert.equal(detectProxyInputKind('   '), 'manual');
});

test('matchProxyRegion accurately classifies emoji, English codes, and Chinese node names', () => {
  assert.equal(PROXY_REGION_CHIPS.length, 9);
  assert.equal(matchProxyRegion('🇭🇰 HK01 | IEPL', 'HK'), true);
  assert.equal(matchProxyRegion('香港 02 节点', 'HK'), true);
  assert.equal(matchProxyRegion('HK-Premium', 'JP'), false);

  assert.equal(matchProxyRegion('🇹🇼 台湾 01', 'TW'), true);
  assert.equal(matchProxyRegion('TW03-Taipei', 'TW'), true);

  assert.equal(matchProxyRegion('🇯🇵 东京 01', 'JP'), true);
  assert.equal(matchProxyRegion('JP-Osaka-Hy2', 'JP'), true);

  assert.equal(matchProxyRegion('🇸🇬 新加坡 狮城 01', 'SG'), true);
  assert.equal(matchProxyRegion('SG01-AnyTLS', 'SG'), true);

  assert.equal(matchProxyRegion('🇺🇸 美国 洛杉矶 01', 'US'), true);
  assert.equal(matchProxyRegion('US-San-Jose-VLESS', 'US'), true);

  assert.equal(matchProxyRegion('🇰🇷 韩国 首尔 01', 'KR'), true);
  assert.equal(matchProxyRegion('🇬🇧 英国 伦敦 01', 'UK'), true);
  assert.equal(matchProxyRegion('🇩🇪 德国 法兰克福 01', 'DE'), true);

  assert.equal(matchProxyRegion('Any Node Name', 'all'), true);
});

test('matchesMultiTermSearch requires every whitespace-separated term (AND search)', () => {
  assert.equal(matchesMultiTermSearch('🇭🇰 香港 01 vless', '香港 vless'), true);
  assert.equal(matchesMultiTermSearch('🇭🇰 香港 01 vless', '香港 trojan'), false);
  assert.equal(matchesMultiTermSearch('🇺🇸 US 02 hysteria2', '  us   hy  '), true);
  assert.equal(matchesMultiTermSearch('🇺🇸 US 02 hysteria2', ''), true);
});

test('extractFileBasename handles Windows and POSIX paths cleanly', () => {
  assert.equal(extractFileBasename('E:\\Downloads\\全局配置.yaml'), '全局配置.yaml');
  assert.equal(extractFileBasename('/home/user/clash/profile.yml'), 'profile.yml');
  assert.equal(extractFileBasename('config.yaml'), 'config.yaml');
  assert.equal(extractFileBasename('   '), '');
});

test('proxyFormUrl and proxySummary preserve existing formatting and validation rules', () => {
  const empty = emptyProxyForm();
  assert.equal(proxyFormUrl(empty), null);
  assert.equal(
    proxyFormUrl({ protocol: 'socks5', host: '127.0.0.1', port: '1080', username: 'u', password: 'p' }),
    'socks5://u:p@127.0.0.1:1080',
  );
  assert.equal(
    proxySummary({ protocol: 'vless', name: 'HK-01', sourceName: 'MainSub', server: 'example.com', port: 443 } as any),
    'MainSub · HK-01',
  );
});
