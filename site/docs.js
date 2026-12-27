// The how-it-works and command line pages.

// click a command to copy it
document.querySelectorAll(".cmd").forEach((el) =>
  el.addEventListener("click", async () => {
    if (getSelection().toString()) return; // let people select by hand
    try {
      await navigator.clipboard.writeText(el.querySelector("pre").textContent);
      el.classList.add("copied");
      setTimeout(() => el.classList.remove("copied"), 1200);
    } catch {}
  }),
);

// show commands for wherever this copy of the site is hosted
if (location.protocol.startsWith("http")) {
  document.querySelectorAll(".origin").forEach((el) => (el.textContent = location.origin));
}

// diagrams: honour reduced motion by freezing them on their most telling frame
const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)");
function syncDiagrams() {
  document.querySelectorAll("svg.dg-anim").forEach((svg, i) => {
    if (reduceMotion.matches) {
      svg.pauseAnimations();
      svg.setCurrentTime(i === 0 ? 8 : 0.6);
    } else {
      svg.unpauseAnimations();
    }
  });
}
reduceMotion.addEventListener?.("change", syncDiagrams);
syncDiagrams();
