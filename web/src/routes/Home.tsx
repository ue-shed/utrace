import { A } from "@solidjs/router";

export default function Home() {
  return (
    <section class="hero-page">
      <p class="eyebrow">Unreal trace analysis · in your browser</p>
      <h1 class="hero-title">Find the frame. Follow the work.</h1>
      <p class="hero-lede">
        Open a <code>.utrace</code> capture to explore frames, CPU timers, GPU
        work, and performance counters. Compare captures to investigate a
        regression.
      </p>
      <div class="hero-actions">
        <A class="btn primary" href="/utrace">
          Open trace workspace
        </A>
        <A class="btn ghost" href="/utrace/compare">
          Compare captures
        </A>
        <A class="btn ghost" href="/uasset">
          Inspect .uasset
        </A>
      </div>
      <p class="hero-note">
        Files stay in this browser. Inspection runs in a dedicated WASM worker.
      </p>
    </section>
  );
}
