import { expect, test, type Page } from "@playwright/test";

// The Show scenes' music: one Music control, a song of its own for each scene that has one, and a
// box beside the board that says what it does.

async function open(page: Page): Promise<string[]> {
  const songs: string[] = [];
  page.on("request", (r) => {
    const name = /\/audio\/(starts-[a-z-]+\.mp3)$/.exec(new URL(r.url()).pathname)?.[1];
    if (name) songs.push(name);
  });
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/?mode=starts");
  await expect(page.getByTestId("starts-scene-new-year")).toHaveAttribute("aria-pressed", "true");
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

  // Muting lets the beat go as Off does, and unmuting takes it up again.
  await sound.click();
  await expect(how).toContainText("Turn on Music and the flaps flip on the beat.");
  await sound.click();
  await expect(music).toHaveText("Music: on");
  await expect(how).toContainText("The flaps are flipping on the beat.");

  // Off stops the music and leaves the flap sound on. Nobody else wants the beat, so it goes.
  await music.click();
  await expect(music).toHaveText("Music: off");
  await expect(sound).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("starts-sound-delay")).toHaveCount(0);
  await expect(how).toContainText("Turn on Music and the flaps flip on the beat.");
});

test("turning the sound on turns the music on, after an Off too", async ({ page }) => {
  await open(page);
  const sound = page.getByTestId("starts-sound");
  const music = page.getByTestId("starts-music-sync");
  await expect(music).toHaveText("Music: off");
  await sound.click();
  await expect(music).toHaveText("Music: on");
  await music.click();
  await expect(music).toHaveText("Music: off");
  await sound.click();
  await sound.click();
  await expect(music).toHaveText("Music: on");
});

test("Music off is this viewer's own: nobody else's music stops", async ({ page, context }) => {
  await open(page);
  const other = await context.newPage();
  await other.goto("/?mode=starts");
  const theirs = other.getByTestId("starts-music-sync");
  await theirs.click();
  await expect(theirs).toHaveText("Music: on");

  // This viewer has not pressed it: off, and the text says what the flaps are doing.
  const mine = page.getByTestId("starts-music-sync");
  await expect(mine).toHaveText("Music: off");
  await expect(page.getByTestId("starts-how")).toContainText("The flaps are flipping on the beat.");
  await expect(page.getByTestId("starts-how")).toContainText("Turn on Music to hear the song.");
  await mine.click();
  await expect(mine).toHaveText("Music: on");
  // Theirs goes off: this viewer's own wish still holds the beat.
  await theirs.click();
  await expect(theirs).toHaveText("Music: off");
  await expect(mine).toHaveText("Music: on");
  await expect(other.getByTestId("starts-how")).toContainText("The flaps are flipping on the beat.");
  await theirs.click();
  await expect(theirs).toHaveText("Music: on");
  // And this one going off leaves theirs, and their beat, alone.
  await mine.click();
  await expect(mine).toHaveText("Music: off");
  // The host takes a socket's messages in order, so a later choice of this page's seen by the
  // other one is past what the press sent.
  await page.getByTestId("starts-scene-fireworks").click();
  await expect(other.getByTestId("starts-scene-fireworks")).toHaveAttribute("aria-pressed", "true");
  await expect(theirs).toHaveText("Music: on");
  await expect(page.getByTestId("starts-how")).toContainText("The flaps are flipping on the beat.");
  await other.close();
});

test("a hidden page's audio is suspended, and comes back with the page", async ({ page }) => {
  await open(page);
  await page.goto("/?mode=starts&debug=1");
  await page.getByTestId("starts-music-sync").click();
  const audio = () =>
    page.evaluate(() => {
      const a = (window.__starts as unknown as { audio(): { ctx: AudioContext; musicPlaying: boolean } }).audio();
      return [a.ctx?.state, a.musicPlaying];
    });
  await expect.poll(audio).toEqual(["running", true]);
  const hide = (hidden: boolean) =>
    page.evaluate((h) => {
      Object.defineProperty(document, "hidden", { configurable: true, get: () => h });
      document.dispatchEvent(new Event("visibilitychange"));
    }, hidden);
  await hide(true);
  await expect.poll(audio).toEqual(["suspended", false]);
  await hide(false);
  await expect.poll(audio).toEqual(["running", true]);
});

test("a browser with no audio says the music is not playing", async ({ page }) => {
  await page.addInitScript(() => {
    Object.defineProperty(window, "AudioContext", { value: undefined });
    Object.defineProperty(window, "webkitAudioContext", { value: undefined });
  });
  await open(page);
  await page.getByTestId("starts-music-sync").click();
  await expect(page.getByTestId("starts-music-sync")).toHaveText("Music: not playing");
});

test("each scene with music plays its own song, and the others none", async ({ page }) => {
  const songs = await open(page);
  const music = page.getByTestId("starts-music-sync");
  const wanted = (song: string) => page.waitForRequest((r) => r.url().endsWith(`/audio/${song}`));

  // The board opens on New Year.
  let asked = wanted("starts-new-year.mp3");
  await music.click();
  await asked;
  asked = wanted("starts-holiday.mp3");
  await page.getByTestId("starts-scene-christmas").click();
  await asked;
  asked = wanted("starts-firecracker.mp3");
  await page.getByTestId("starts-scene-firecracker").click();
  await asked;
  await expect(music).toHaveText("Music: on");
  for (const scene of ["departures", "paint"]) {
    await page.getByTestId(`starts-scene-${scene}`).click();
    await expect(page.getByTestId(`starts-scene-${scene}`)).toHaveAttribute("aria-pressed", "true");
    await expect(music).toHaveCount(0);
  }
  asked = wanted("starts-fireworks.mp3");
  await page.getByTestId("starts-scene-fireworks").click();
  await asked;
  await expect(music).toHaveText("Music: on");
  expect(songs).toEqual(["starts-new-year.mp3", "starts-holiday.mp3", "starts-firecracker.mp3", "starts-fireworks.mp3"]);
});
