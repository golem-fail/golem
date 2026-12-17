const { WarningAggregator, withAndroidManifest, withDangerousMod } = require('expo/config-plugins');
const fs = require('fs');
const path = require('path');

const XML = `<?xml version="1.0" encoding="utf-8"?>
<network-security-config>
  <domain-config cleartextTrafficPermitted="true">
    <domain includeSubdomains="false">localhost</domain>
    <domain includeSubdomains="false">127.0.0.1</domain>
  </domain-config>
</network-security-config>
`;

module.exports = (config) => {
  config = withDangerousMod(config, ['android', async (c) => {
    const dir = path.join(c.modRequest.platformProjectRoot, 'app/src/main/res/xml');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'golem_network_security_config.xml'), XML);
    return c;
  }]);
  return withAndroidManifest(config, (c) => {
    const app = c.modResults.manifest.application[0].$;
    const ours = '@xml/golem_network_security_config';
    const theirs = app['android:networkSecurityConfig'];
    // Not merged: the app's config file may not exist yet when this runs.
    if (theirs && theirs !== ours) {
      WarningAggregator.addWarningAndroid(
        'golem-localhost-cleartext',
        `replaces the app's android:networkSecurityConfig (${theirs}) in this build, so its certificate pins and user CAs do not apply`,
      );
    }
    app['android:networkSecurityConfig'] = ours;
    return c;
  });
};
