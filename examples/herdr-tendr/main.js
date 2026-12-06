import { View, div } from "gpui-kit";
import { h_flex, v_flex } from "gpui-base";
import { exec, theme, settings, nextCommand } from "herdr";
import { discoverMachines, readSessions, readLog, category } from "./data.js";

function stamp(value) {
  const n = Number(value);
  return value != null && Number.isFinite(n) ? n * 1000 : null;
}

function started(meta) {
  const time = stamp(meta?.started_at);
  return time === null ? "Start time unknown" : new Date(time).toLocaleString();
}

function duration(meta) {
  const start = stamp(meta?.started_at);
  const end = stamp(meta?.ended_at) ?? (category(meta) === "running" ? Date.now() : null);
  if (start === null || end === null) return "Duration unknown";
  const seconds = Math.max(0, Math.floor((end - start) / 1000));
  if (seconds < 60) return `${seconds}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ${seconds % 60}s`;
  return `${Math.floor(seconds / 3600)}h ${Math.floor(seconds % 3600 / 60)}m`;
}

function outcome(meta) {
  if (!meta) return "Unknown";
  if (meta.status === "Starting") return "Starting";
  if (meta.status === "Running") return "Running";
  const reason = meta.reason || meta.status;
  const code = meta.code ?? (meta.reason === "ExitedOk" ? 0 : null);
  return `${reason}${code === null ? "" : ` · exit ${code}`}`;
}

function color(meta, t) {
  return { running: t.working, finished: t.done, failed: t.ansi1, unknown: t.muted }[category(meta)];
}

function button(id, label, active, action, t) {
  return div().id(id).h(32).px(12).flex().items_center().rounded(6).cursor_pointer()
    .bg(active ? t.selected : t.raised).hover(s => s.bg(t.hover))
    .text_color(active ? t.foreground : t.muted).child(label).on_click(action);
}

export default class Tendr extends View {
  init(_props, cx) {
    this.hosts = new Map();
    this.filter = "recent";
    this.selected = null;
    this.log = null;
    this.logError = null;
    this.logIdentity = null;
    this.logRequest = 0;
    this.logPending = null;
    this.discovering = false;
    this.discoveryError = null;
    this.handle = cx.focus_handle();
    this.refresh(cx);
    cx.timer.every(5000, cx => { this.refresh(cx); this.refreshDetail(cx); });
    cx.spawn(async cx => {
      for (;;) {
        const command = await nextCommand();
        if (command === "focus") this.handle.focus();
        else if (["running", "recent", "failed"].includes(command)) this.setFilter(command, cx);
        else if (command === "refresh") { this.refresh(cx); this.refreshDetail(cx); }
        else if (command === "next" || command === "previous") this.move(command === "next" ? 1 : -1, cx);
        cx.notify();
      }
    });
  }

  allRows() {
    return [...this.hosts.values()].flatMap(host => host.rows);
  }

  visibleRows() {
    return this.allRows().filter(row => this.matches(row)).sort((a, b) =>
      (stamp(b.meta?.started_at) ?? 0) - (stamp(a.meta?.started_at) ?? 0) || a.key.localeCompare(b.key));
  }

  matches(row) {
    return this.filter === "recent" || category(row.meta) === this.filter;
  }

  selectedRow() {
    return this.allRows().find(row => row.key === this.selected);
  }

  setFilter(filter, cx) {
    this.filter = filter;
    const row = this.selectedRow();
    if (row && !this.matches(row)) {
      this.selected = null;
      this.log = null;
      this.logError = null;
      this.logPending = null;
      ++this.logRequest;
    }
    cx.notify();
  }

  move(delta, cx) {
    const rows = this.visibleRows();
    if (!rows.length) return;
    const index = rows.findIndex(row => row.key === this.selected);
    const next = index < 0 ? (delta > 0 ? 0 : rows.length - 1) : (index + delta + rows.length) % rows.length;
    this.pick(rows[next], cx);
  }

  refresh(cx) {
    if (this.discovering) return;
    this.discovering = true;
    cx.spawn(async cx => {
      try {
        const machines = await discoverMachines(exec);
        this.discoveryError = null;
        const keys = new Set(machines.map(machine => machine.key));
        for (const key of this.hosts.keys()) if (!keys.has(key)) this.hosts.delete(key);
        for (const machine of machines) {
          let host = this.hosts.get(machine.key);
          if (!host) {
            host = { machine, rows: [], error: null, updatedAt: null, loading: false };
            this.hosts.set(machine.key, host);
          }
          host.machine = machine;
          this.refreshMachine(host, cx);
        }
      } catch (e) {
        this.discoveryError = `Machine discovery failed; displayed data may be stale: ${e}`;
      } finally {
        this.discovering = false;
        cx.notify();
      }
    });
  }

  refreshMachine(host, cx) {
    if (host.loading) return;
    host.loading = true;
    cx.spawn(async cx => {
      try {
        const result = await readSessions(exec, host.machine, host.rows);
        host.rows = result.rows;
        host.error = result.error;
        if (result.updatedAt !== null) host.updatedAt = result.updatedAt;
      } catch (e) {
        host.error = String(e);
        host.rows = host.rows.map(row => ({ ...row, error: String(e) }));
      } finally {
        host.loading = false;
        if (this.selectedRow()?.machineKey === host.machine.key) this.refreshDetail(cx);
        cx.notify();
      }
    });
  }

  pick(row, cx) {
    if (row.key === this.selected) return;
    this.selected = row.key;
    this.log = null;
    this.logError = null;
    this.logIdentity = null;
    this.refreshDetail(cx);
    this.handle.focus();
    cx.notify();
  }

  refreshDetail(cx) {
    const row = this.selectedRow();
    if (!row || !row.meta || row.error) return;
    const identity = JSON.stringify([row.key, row.meta.run_id]);
    if (this.logPending === identity) return;
    if (this.logIdentity !== identity) { this.log = null; this.logError = null; }
    this.logIdentity = identity;
    this.logPending = identity;
    const request = ++this.logRequest;
    cx.spawn(async cx => {
      try {
        const text = await readLog(exec, row);
        if (this.logRequest === request && this.selected === row.key && this.selectedRow()?.meta?.run_id === row.meta.run_id) {
          this.log = text;
          this.logError = null;
        }
      } catch (e) {
        if (this.logRequest === request && this.selected === row.key) this.logError = String(e);
      } finally {
        if (this.logRequest === request) this.logPending = null;
        cx.notify();
      }
    });
  }

  row(row, t) {
    const selected = this.selected === row.key;
    return v_flex().id(`session-${row.key}`).h(78).flex_none().px(12).py(10).gap(6)
      .rounded(7).cursor_pointer().bg(selected ? t.selected : t.background).hover(s => s.bg(t.hover))
      .on_click((_e, cx) => this.pick(row, cx))
      .child(h_flex().gap(8).items_center()
        .child(div().flex_1().min_w(0).truncate().font_semibold().child(`${row.namespace}/${row.name}`))
        .child(div().text_size(11).text_color(row.error ? t.ansi3 : color(row.meta, t)).child(`${row.error ? "Stale · " : ""}${outcome(row.meta)}`)))
      .child(div().text_size(11).text_color(t.muted).truncate().child(`${started(row.meta)} · ${duration(row.meta)}`));
  }

  inspector(t) {
    const row = this.selectedRow();
    if (!row) return v_flex().flex_1().min_w(0).p(24).gap(10)
      .child(div().text_size(18).font_semibold().child("Inspect a session"))
      .child(div().text_color(t.muted).child(this.selected ? "This session is no longer retained or its machine was removed." : "Select a session to see its command, outcome and latest output."));
    const meta = row.meta;
    const stale = Boolean(row.error || this.discoveryError);
    const command = meta?.launch_spec?.argv?.map(arg => JSON.stringify(arg)).join(" ") || "Command unavailable";
    const text = this.log ?? (this.logError ? "" : this.logPending ? "Loading output…" : "Output unavailable");
    const lines = text.replace(/\r\n/g, "\n").replace(/\n$/, "").split("\n");
    const width = Math.max(400, ...lines.map(line => Math.min(line.length, 10000) * 8 + 32));
    return v_flex().flex_1().min_w(0).min_h(0)
      .child(v_flex().flex_none().p(18).gap(8).border_b(1).border_color(t.border)
        .child(div().h(28).flex_none().text_size(18).font_semibold().truncate().child(`${row.namespace}/${row.name}`))
        .child(div().text_color(t.muted).child(row.machineName))
        .child(div().text_color(color(meta, t)).child(outcome(meta)))
        .child(div().text_size(12).text_color(t.muted).child(`${started(meta)} · ${duration(meta)}`))
        .child(div().id("tendr-command").max_h(90).overflow_y_scrollbar().text_size(12).font_family(settings().font_family ?? "JetBrains Mono").child(command))
        .when(meta?.transition_provenance?.kind === "inferred", el => el.child(div().text_color(t.ansi3).child("Outcome inferred by Tendr, not directly observed.")))
        .when(stale, el => el.child(div().text_color(t.ansi3).child(`Stale data · ${row.error || "Machine discovery failed"}`))))
      .child(h_flex().flex_none().px(18).py(10).justify_between()
        .child(div().font_semibold().child("Latest 100 output lines"))
        .child(div().text_color(t.muted).text_size(11).child(this.logPending ? "Refreshing…" : "Updates every 5s")))
      .when(Boolean(this.logError), el => el.child(div().px(18).py(6).text_color(t.ansi1).child(`Output unavailable${this.log !== null ? "; previous output is stale" : ""}: ${this.logError}`)))
      .child(div().id(`tendr-output-y-${row.key}`).flex_1().min_h(0).overflow_y_scrollbar()
        .child(v_flex().id(`tendr-output-x-${row.key}`).min_w(width).overflow_x_scrollbar().px(16).pb(12)
          .font_family(settings().font_family ?? "JetBrains Mono").text_size(12)
          .children(lines.map((line, i) => div().id(`output-${i}`).h(20).flex_none().child(line.length > 10000 ? line.slice(0, 10000) + "… (line truncated)" : line || " ")))))
      .when(this.log === "", el => el.child(div().px(18).pb(12).text_color(t.muted).child("No output recorded.")));
  }

  render() {
    const t = theme();
    const rows = this.allRows();
    const counts = { running: rows.filter(row => category(row.meta) === "running").length, recent: rows.length, failed: rows.filter(row => category(row.meta) === "failed").length };
    const busy = this.discovering || [...this.hosts.values()].some(host => host.loading);
    return v_flex().id("tendr-root").size_full().min_h(0).bg(t.background).text_color(t.foreground).text_size(13)
      .track_focus(this.handle).on_key_down((e, cx) => {
        if (e.key === "down") { this.move(1, cx); cx.stop_propagation(); }
        if (e.key === "up") { this.move(-1, cx); cx.stop_propagation(); }
      })
      .child(h_flex().flex_none().p(16).gap(12).items_center().border_b(1).border_color(t.border)
        .child(div().text_size(20).font_semibold().child("Tendr"))
        .child(div().text_color(t.muted).child("Across your machines"))
        .child(div().flex_1())
        .child(button("tendr-refresh", busy ? "Refreshing…" : "Refresh", false, (_e, cx) => { this.refresh(cx); this.refreshDetail(cx); }, t)))
      .child(h_flex().flex_none().px(16).py(10).gap(8).border_b(1).border_color(t.border)
        .children(["running", "recent", "failed"].map(filter => button(`filter-${filter}`, `${filter[0].toUpperCase()}${filter.slice(1)} · ${counts[filter]}`, this.filter === filter, (_e, cx) => this.setFilter(filter, cx), t))))
      .when(Boolean(this.discoveryError), el => el.child(div().px(16).py(8).text_color(t.ansi3).child(this.discoveryError)))
      .child(h_flex().flex_1().min_h(0).items_stretch().overflow_hidden()
        .child(v_flex().id("tendr-sessions").flex_1().min_w(280).min_h(0).overflow_y_scrollbar().border_r(1).border_color(t.border)
          .children([...this.hosts.values()].map(host => {
            const filtered = host.rows.filter(row => this.matches(row)).sort((a, b) => (stamp(b.meta?.started_at) ?? 0) - (stamp(a.meta?.started_at) ?? 0));
            return v_flex().flex_none().px(10).py(8).gap(4)
              .child(h_flex().px(4).py(6).gap(8).items_center()
                .child(div().font_semibold().child(host.machine.name))
                .child(div().flex_1())
                .child(div().text_size(11).text_color(t.muted).child(host.loading ? "Refreshing…" : host.updatedAt ? `Checked ${new Date(host.updatedAt).toLocaleTimeString()}` : "Not yet checked")))
              .when(Boolean(host.error), el => el.child(div().px(4).py(6).text_size(12).text_color(t.ansi3).child(`${host.updatedAt ? "Stale · " : ""}${host.error}`)))
              .children(filtered.map(row => this.row(row, t)))
              .when(!filtered.length && !host.error, el => el.child(div().px(4).py(10).text_color(t.muted).child(host.loading ? "Loading sessions…" : this.filter === "recent" ? "No retained sessions" : `No ${this.filter} sessions`)));
          })))
        .child(this.inspector(t)))
      .child(div().flex_none().px(16).py(9).border_t(1).border_color(t.border).text_size(11).text_color(t.muted)
        .child("Read-only · Connected Herdr machines only · History includes retained sessions; prune/replace removes it · ↑/↓ selects sessions"));
  }
}
