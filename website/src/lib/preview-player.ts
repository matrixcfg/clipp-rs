// One video element serves both the library tiles and the open player.
export function createPlayer(
  video: HTMLVideoElement,
  surface: HTMLElement,
  base: string,
  controls: { layout(): void; sync(): void; failed(preview: boolean): void },
) {
  let hovering = '';
  let timer: ReturnType<typeof setInterval> | undefined;
  let generation = 0;

  function stop() {
    generation++;
    clearInterval(timer);
    timer = undefined;
    video.onerror = null;
    video.pause();
    video.hidden = true;
    hovering = '';
    surface.style.clipPath = '';
  }

  function sync(source: number, error?: Error) {
    if (source !== generation) return;
    // Autoplay denial and interrupted play requests leave the source usable.
    if (!video.error && error?.name !== 'NotSupportedError') {
      controls.sync();
      return;
    }
    const preview = !!hovering;
    stop();
    controls.failed(preview);
  }

  function resume() {
    const source = generation;
    void video.play().catch((error) => sync(source, error));
  }

  function play(id: string, preview = false) {
    // A favorite toggle rebuilds the same tile under the pointer.
    if (preview && id && hovering === id) return;
    stop();
    if (!id) return;
    const source = generation;
    hovering = preview ? id : '';
    video.loop = preview;
    video.hidden = preview;
    video.muted = true;
    video.src = base + 'media/' + id + '.mp4';
    video.onerror = () => {
      // A queued event from an earlier load can reach the new listener.
      if (video.error) sync(source);
    };
    if (!preview) {
      requestAnimationFrame(() => {
        if (source === generation) controls.layout();
      });
    }
    // Only the Slint controls need polling. The browser presents all video frames.
    timer = setInterval(() => sync(source), 100);
    resume();
  }

  return {
    get hovering() {
      return hovering;
    },
    play,
    stop,
    toggle() {
      if (timer === undefined) return;
      if (video.paused) resume();
      else video.pause();
    },
  };
}
