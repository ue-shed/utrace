import { A } from "@solidjs/router";
import type { ParentProps } from "solid-js";

export function Shell(props: ParentProps) {
  return (
    <div class="shell">
      <header class="topbar">
        <A href="/" class="brand">
          <span class="brand-mark">UT</span>
          <span class="brand-name">utrace</span>
        </A>
        <nav class="nav">
          <A href="/uasset" activeClass="active" end={false}>
            .uasset
          </A>
          <A href="/utrace" activeClass="active" end>
            .utrace
          </A>
          <A href="/utrace/compare" activeClass="active" end>
            compare
          </A>
          <A href="/utrace/run" activeClass="active" end>
            run
          </A>
        </nav>
      </header>
      <main class="main">{props.children}</main>
    </div>
  );
}
