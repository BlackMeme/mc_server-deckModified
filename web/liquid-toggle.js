/* LiquidToggle — vanilla adaptation for MC Server Deck's non-React web client.
   The source study uses a 92px track and a 36px droplet. Five pixels of
   air remain around the thumb: the same inset at both ends and above/below.

   There is ONE body, not a trailing second blob. The thumb stretches slightly
   along the direction of travel; a delayed second blob reads as a tail and
   separates into two circles on a fast drag. This keeps the droplet crisp.

   The original TSX uses Framer Motion springs. This app is intentionally
   vanilla HTML/JS, so the same pointer/keyboard behaviour is kept with a
   native transform transition rather than adding an unused React runtime. */
export class LiquidToggle {
  constructor(input, track) {
    this.input = input;
    this.track = track;
    this.startX = 0;
    this.startChecked = input.checked;
    this.dragged = false;

    this.sync = () => {
      track.dataset.on = String(input.checked);
      track.setAttribute("aria-checked", String(input.checked));
    };
    input.addEventListener("change", this.sync);
    this.sync();

    track.addEventListener("pointerdown", (event) => {
      event.preventDefault();
      this.startX = event.clientX;
      this.startChecked = input.checked;
      this.dragged = false;
      try { track.setPointerCapture(event.pointerId); } catch (_) { /* synthetic pointer */ }
    });

    track.addEventListener("pointermove", (event) => {
      if (!track.hasPointerCapture?.(event.pointerId)) return;
      const delta = event.clientX - this.startX;
      if (Math.abs(delta) > 3) this.dragged = true;
      const origin = this.startChecked ? 44 : 0;
      const x = Math.max(0, Math.min(44, origin + delta));
      const stretch = this.dragged ? 1.08 : 1;
      track.querySelector(".liq-thumb").style.transform =
        "translateX(" + x + "px) scaleX(" + stretch + ")";
    });

    const release = (event) => {
      if (!track.hasPointerCapture?.(event.pointerId)) return;
      try { track.releasePointerCapture(event.pointerId); } catch (_) { /* already released */ }
      const delta = event.clientX - this.startX;
      input.checked = this.dragged
        ? (delta > 0 ? true : delta < 0 ? false : this.startChecked)
        : !this.startChecked;
      track.querySelector(".liq-thumb").style.transform = "";
      input.dispatchEvent(new Event("change", { bubbles: true }));
    };
    track.addEventListener("pointerup", release);
    track.addEventListener("pointercancel", release);
    track.addEventListener("click", (event) => event.preventDefault());
  }
}
window.LiquidToggle = LiquidToggle;
