// The query page's component. What it starts from is the JSON in the
// root's `data-initial`; nothing the user typed is ever part of a script.
document.addEventListener("alpine:init", () => {
  Alpine.data("queryPage", () => ({
    kind: "find",
    db: "",
    coll: "",
    collections: [],
    findFilter: "",
    findSort: "",
    findProjection: "",
    findLimit: 50,
    aggPipeline: "",
    aggLimit: 200,
    cmdBody: "",
    busy: false,

    async init() {
      let initial = {};
      try {
        initial = JSON.parse(this.$root.dataset.initial || "{}");
      } catch (_) {
        initial = {};
      }
      const form = initial.form || {};
      this.kind = initial.kind || "find";
      this.apply(this.kind, form);
      if (this.db) await this.onDbChange(this.db);
    },

    // Put a submitted form (this page's own, or a history entry's) back.
    apply(kind, form) {
      if (form.db !== undefined) this.db = form.db;
      if (form.coll !== undefined) this.coll = form.coll;
      if (kind === "find") {
        this.findFilter = form.filter || "";
        this.findSort = form.sort || "";
        this.findProjection = form.projection || "";
        this.findLimit = form.limit || 50;
      } else if (kind === "aggregate") {
        this.aggPipeline = form.pipeline || "";
        this.aggLimit = form.limit || 200;
      } else if (kind === "runCommand") {
        this.cmdBody = form.command || "";
      }
    },

    async onDbChange(value) {
      this.db = value;
      this.collections = [];
      if (!value) return;
      try {
        const r = await fetch(`/query/_collections?db=${encodeURIComponent(value)}`);
        if (!r.ok) return;
        const payload = await r.json();
        this.collections = payload.collections || [];
      } catch (_) {
        // Free-text entry still works: leave the suggestions empty.
      }
    },

    async loadHistory(id, kind) {
      const r = await fetch(`/query/history/${encodeURIComponent(id)}`);
      if (!r.ok) return;
      const form = await r.json();
      this.kind = kind;
      this.apply(kind, form);
      if (this.db) await this.onDbChange(this.db);
    },
  }));
});
