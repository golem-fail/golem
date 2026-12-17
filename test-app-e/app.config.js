// APP_VARIANT=test (golem.toml's `updates` profile) makes a build that takes
// its JS from golem's update server on localhost:8090, the app's
// `updates_port` there.
module.exports = ({ config }) => {
  if (process.env.APP_VARIANT !== 'test') return config;
  return {
    ...config,
    runtimeVersion: { policy: 'fingerprint' },
    updates: {
      url: 'http://localhost:8090/manifest',
      enabled: true,
      checkAutomatically: 'ON_LOAD',
      fallbackToCacheTimeout: 30000,
    },
    plugins: [...(config.plugins || []), './plugins/golem-localhost-cleartext.js'],
  };
};
