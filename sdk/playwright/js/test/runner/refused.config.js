const { defineConfig } = require('../../test');

module.exports = defineConfig({
  testMatch: 'page.spec.js',
  reporter: 'line',
  outputDir: process.env.OUTPUT,
  use: { baseURL: 'http://localhost:9', ...JSON.parse(process.env.USE) },
});
