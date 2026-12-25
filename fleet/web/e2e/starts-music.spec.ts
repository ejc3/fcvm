import { expect, test, type Page } from "@playwright/test";

// The Show scenes' music: one Music control, a song of its own for each scene that has one, and a
// box beside the board that says what it does.

async function open(page: Page): Promise<string[]> {
  const songs: string[] = [];
  page.on("request", (r) => {
    const name = /\/audio\/(starts-[a-z]+\.mp3)$/.exec(new URL(r.url()).pathname)?.[1];
    if (name) songs.push(name);
  });
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/?mode=starts");
  await expect(page.getByTestId("starts-scene-christmas")).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("starts-provenance")).toContainText("Simulated feed");
  return songs;
}

test("one press on Music turns the sound on too", async ({ page }) => {
  await open(page);
  const sound = page.getByTestId("starts-sound");
  const music = page.getByTestId("starts-music-sync");
  const how = page.getByTestId("starts-how");
  await expect(sound).toHaveAttribute("aria-pressed", "false");
  await expect(music).toHaveText("Music: off");
  await expect(how).toContainText("Turn on Music and the flaps flip on the beat.");
  await expect(how).not.toContainText("Right now");
  await expect(page.getByTestId("starts-sound-delay")).toHaveCount(0);

  await music.click();
  await expect(sound).toHaveAttribute("aria-pressed", "true");
  await expect(music).toHaveText("Music: on");
  await expect(music).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("starts-sound-delay")).toContainText("Sound delay: +0 ms");
  await expect(page.getByTestId("starts-sound-delay")).toHaveAttribute("title", "For Bluetooth speakers, which play late");
  await expect(page.getByTestId("starts-beat-err")).toContainText(/Flips land within .+ of the beat/);
  await expect(how).toContainText(/Right now 99 of 100 flips land within .+ of the beat\./);
  // The box stays short enough for the recent VMs to be on a 1280x720 screen.
  await expect(page.getByRole("heading", { name: "Recent verified VMs" })).toBeInViewport({ ratio: 1 });
  await expect(page.getByTestId("starts-waterfall")).toBeInViewport();

  // Off stops the music and leaves the flap sound on.
  await music.click();
  await expect(music).toHaveText("Music: off");
  await expect(sound).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("starts-sound-delay")).toHaveCount(0);
});

test("each scene with music plays its own song, and the others none", async ({ page }) => {
  const songs = await open(page);
  const music = page.getByTestId("starts-music-sync");
  const wanted = (song: string) => page.waitForRequest((r) => r.url().endsWith(`/audio/${song}`));

  let asked = wanted("starts-holiday.mp3");
  await music.click();
  await asked;
  asked = wanted("starts-firecracker.mp3");
  await page.getByTestId("starts-scene-firecracker").click();
  await asked;
  await expect(music).toHaveText("Music: on");
  asked = wanted("starts-fireworks.mp3");
  await page.getByTestId("starts-scene-fireworks").click();
  await asked;
  for (const scene of ["departures", "paint"]) {
    await page.getByTestId(`starts-scene-${scene}`).click();
    await expect(page.getByTestId(`starts-scene-${scene}`)).toHaveAttribute("aria-pressed", "true");
    await expect(music).toHaveCount(0);
  }
  await page.getByTestId("starts-scene-christmas").click();
  await expect(music).toHaveText("Music: on");
  expect(songs).toEqual(["starts-holiday.mp3", "starts-firecracker.mp3", "starts-fireworks.mp3"]);
});
