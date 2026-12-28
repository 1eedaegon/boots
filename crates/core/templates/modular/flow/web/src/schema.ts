// Made from app.yaml by `boots check` and `boots dev`; do not edit.

export type Role = "customer" | "admin";

export interface Note {
  id: string;
  owner: string;
  title: string;
  body?: string;
  summary?: string;
}

/** Each record, and what a client may write of it. */
export interface Records {
  note: { is: Note; input: { title: string; body?: string | null } };
}

/** Each flow started over HTTP: its input, the `{…}` of its route, and what its steps show. */
export interface Flows {
  summarize: { input: Record<string, never>; params: { id: string }; steps: { ask: Step<null, null>; save: Step<null, null> } };
}

export interface Step<Outcome, Out> {
  state: "todo" | "running" | "waiting" | "done" | "skipped" | "failed" | "undoing" | "undone";
  outcome: Outcome | "timeout" | null;
  out: Out | null;
}

export const routes: Record<keyof Flows, readonly [method: string, path: string]> = {
  summarize: ["POST", "/note/{id}/summarize"],
};
