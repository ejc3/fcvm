const { defineConfig, devices } = require('../../test');

const port = Number(process.env.PORT);
module.exports = defineConfig({
  testMatch: '*.spec.js',
  workers: 3,
  fullyParallel: true,
  reporter: 'line',
  outputDir: process.env.OUTPUT,
  webServer: { command: `node server.js`, port, env: { PORT: String(port) } },
  use: { baseURL: `http://localhost:${port}`, trace: 'on', video: 'on' },
  projects: [
    { name: 'chromium', use: { ...devices['Desktop Chrome'] } },
    { name: 'webkit', use: { ...devices['iPhone 15'] } },
  ],
});
