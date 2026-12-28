import assert from 'node:assert/strict';
import test, { type TestContext } from 'node:test';
import { createPlayer } from '../src/lib/preview-player.ts';

function setup(t: TestContext) {
  t.mock.timers.enable({ apis: ['setInterval'] });
  const frames: FrameRequestCallback[] = [];
  globalThis.requestAnimationFrame = (callback) => frames.push(callback);
  t.after(() => {
    Reflect.deleteProperty(globalThis, 'requestAnimationFrame');
  });

  const video = {
    hidden: true,
    loop: false,
    muted: false,
    paused: true,
    error: null as { code: number } | null,
    onerror: null as (() => void) | null,
    pause: t.mock.fn(() => {
      video.paused = true;
    }),
    play: t.mock.fn(() => Promise.resolve()),
  };
  const surface = { style: { clipPath: '' } };
  const controls = { sync: t.mock.fn(), layout: t.mock.fn(), failed: t.mock.fn() };
  const player = createPlayer(
    video as unknown as HTMLVideoElement,
    surface as HTMLElement,
    '/',
    controls,
  );
  return { player, video, surface, controls, frames };
}

test('a media error before metadata stops polling and disables only the open player', async (t) => {
  const { player, video, controls, frames } = setup(t);
  const pending = Promise.withResolvers<void>();
  video.play.mock.mockImplementation(() => pending.promise);
  player.play('missing');
  assert.equal(video.pause.mock.callCount(), 1);
  const clear = t.mock.method(globalThis, 'clearInterval');
  video.error = { code: 4 };
  video.onerror!();
  pending.reject(new DOMException('', 'NotSupportedError'));
  await Promise.resolve();
  frames[0]!(0);
  t.mock.timers.tick(500);
  assert.equal(clear.mock.callCount(), 1);
  assert.ok(clear.mock.calls[0]!.arguments[0]);
  assert.equal(controls.failed.mock.callCount(), 1);
  assert.deepEqual(controls.failed.mock.calls[0]!.arguments, [false]);
  assert.equal(controls.layout.mock.callCount(), 0);
  assert.equal(controls.sync.mock.callCount(), 0);
  assert.equal(video.hidden, true);
  assert.equal(video.onerror, null);
});

test('autoplay denial and interrupted play are retryable, unsupported media is terminal', async (t) => {
  const { player, video, controls } = setup(t);
  let reason = 'NotAllowedError';
  video.play.mock.mockImplementation(() => Promise.reject(new DOMException('', reason)));
  player.play('clip');
  await Promise.resolve();
  reason = 'AbortError';
  player.toggle();
  await Promise.resolve();
  assert.equal(controls.failed.mock.callCount(), 0);
  assert.equal(video.hidden, false);
  reason = 'NotSupportedError';
  player.toggle();
  await Promise.resolve();
  assert.equal(video.play.mock.callCount(), 3);
  assert.equal(controls.failed.mock.callCount(), 1);
  const count = controls.sync.mock.callCount();
  t.mock.timers.tick(500);
  assert.equal(controls.sync.mock.callCount(), count);
});

test('late failures cannot stop a replacement or a reopened copy of the same sample', async (t) => {
  const { player, video, controls } = setup(t);
  const pending = Promise.withResolvers<void>();
  video.play.mock.mockImplementationOnce(() => pending.promise);
  player.play('clip', true);
  const oldError = video.onerror!;
  player.play('other');
  player.play('clip');
  pending.reject(new DOMException('', 'NotSupportedError'));
  await Promise.resolve();
  video.onerror!(); // A queued event without an error on the new load.
  video.error = { code: 3 };
  oldError();
  video.error = null;
  t.mock.timers.tick(100);
  assert.equal(controls.failed.mock.callCount(), 0);
  assert.equal(controls.sync.mock.callCount(), 1);
  assert.equal(video.hidden, false);
  assert.equal(video.loop, false);
});

test('retrying the failed sample ignores the original play promise and animation frame', async (t) => {
  const { player, video, controls, frames } = setup(t);
  const pending = Promise.withResolvers<void>();
  video.play.mock.mockImplementationOnce(() => pending.promise);
  player.play('clip');
  video.error = { code: 2 };
  video.onerror!();
  assert.equal(controls.failed.mock.callCount(), 1);

  video.error = null;
  player.play('clip');
  pending.reject(new DOMException('', 'NotSupportedError'));
  await Promise.resolve();
  for (const frame of frames) frame(0);
  t.mock.timers.tick(100);
  assert.equal(video.play.mock.callCount(), 2);
  assert.equal(controls.failed.mock.callCount(), 1);
  assert.equal(controls.layout.mock.callCount(), 1);
  assert.equal(controls.sync.mock.callCount(), 1);
  assert.equal(video.hidden, false);
});

test('closing the player invalidates a pending manual play request', async (t) => {
  const { player, video, controls } = setup(t);
  player.play('clip');
  const pending = Promise.withResolvers<void>();
  video.play.mock.mockImplementationOnce(() => pending.promise);
  player.toggle();
  player.stop();
  pending.reject(new DOMException('', 'NotSupportedError'));
  await Promise.resolve();
  t.mock.timers.tick(100);
  assert.equal(video.play.mock.callCount(), 2);
  assert.equal(controls.failed.mock.callCount(), 0);
  assert.equal(controls.sync.mock.callCount(), 0);
  assert.equal(video.hidden, true);
});

test('rebuilding a hovered tile preserves playback and a failed hover clears its surface', (t) => {
  const { player, video, surface, controls } = setup(t);
  player.play('clip', true);
  surface.style.clipPath = 'inset(5px)';
  video.hidden = false;
  video.muted = false;
  player.play('clip', true);
  assert.equal(video.play.mock.callCount(), 1);
  assert.equal(video.loop, true);
  assert.equal(video.muted, false);
  assert.equal(player.hovering, 'clip');
  // The poll can observe the terminal error before the event is delivered.
  video.error = { code: 2 };
  t.mock.timers.tick(500);
  assert.deepEqual(controls.failed.mock.calls[0]!.arguments, [true]);
  assert.equal(controls.sync.mock.callCount(), 0);
  assert.equal(player.hovering, '');
  assert.equal(surface.style.clipPath, '');
  assert.equal(video.hidden, true);
});
