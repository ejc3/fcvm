const fs = require('node:fs');
const { test, expect } = require('../../test');

for (const name of ['one', 'two', 'three']) {
  test(name, async ({ page }) => {
    await page.goto(`/${name}`);
    await expect(page.locator('h1')).toHaveText(`/${name}`);
    await page.getByRole('button').click();
    await expect(page.getByRole('button')).toHaveText('clicked');
  });
}

test('a video comes back to this host', async ({ page }, info) => {
  await page.goto('/video');
  const video = page.video();
  await page.close();
  await video.saveAs(info.outputPath('mine.webm'));
  expect(fs.statSync(info.outputPath('mine.webm')).size).toBeGreaterThan(0);
});
