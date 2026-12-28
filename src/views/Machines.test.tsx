// @vitest-environment jsdom
import { act } from "react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { cleanup, mount } from "../test-utils/mount";
import { Machines } from "./Machines";

const report = {
  name: "vps",
  target: "me@vps",
  differing: ["pdf"],
  left_out: [],
  skipped_links: [],
  warning: null,
  git_paused: false,
  skills: [{ name: "docx", action: "add" }, { name: "pdf", action: "conflict" }],
  presets: [],
  agents: [],
};
const replica = {
  name: "vps",
  target: "me@vps",
  last_synced_at: null as number | null,
  last_error: null,
  differing: [] as string[],
  left_out: [],
  syncing: false,
};
const api = vi.hoisted(() => ({
  listReplicas: vi.fn(),
  getReplicaStatus: vi.fn(),
  listTailscaleMachines: vi.fn(),
  getSshAddress: vi.fn(),
  addReplica: vi.fn(),
  syncReplica: vi.fn(),
  removeReplica: vi.fn(),
}));
vi.mock("../lib/tauri", () => api);
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));

beforeEach(() => {
  vi.clearAllMocks();
  api.listReplicas.mockResolvedValue([]);
  api.getReplicaStatus.mockResolvedValue({ source: null, last_applied_at: null, saved_copies: null });
  api.listTailscaleMachines.mockResolvedValue([
    { name: "vps", address: "vps.net.ts.net", os: "linux", online: true },
  ]);
  api.getSshAddress.mockResolvedValue("me@vps.net.ts.net");
  api.syncReplica.mockResolvedValue(report);
  api.removeReplica.mockResolvedValue(undefined);
});
afterEach(cleanup);

async function open() {
  let node!: HTMLElement;
  await act(async () => {
    node = mount(<Machines />);
  });
  return node;
}

async function press(node: HTMLElement, label: string) {
  const buttons = [...node.querySelectorAll("button")];
  const button = buttons.find((b) => b.textContent!.startsWith(label));
  await act(async () => button!.click());
}

it("adds a machine only after its fingerprint was confirmed, and drops it when the preview is cancelled", async () => {
  api.addReplica
    .mockResolvedValueOnce({ state: "unknown_host", fingerprint: "SHA256:abc" })
    .mockResolvedValueOnce({ state: "added", preview: report });
  const node = await open();
  await press(node, "machines.add");
  await press(node, "vps");
  await press(node, "machines.connect");
  expect(api.addReplica).toHaveBeenLastCalledWith("me@vps.net.ts.net", "vps", undefined);
  expect(node.textContent).toContain("SHA256:abc");

  await press(node, "machines.trust");
  expect(api.addReplica).toHaveBeenLastCalledWith("me@vps.net.ts.net", "vps", "SHA256:abc");
  expect(node.textContent).toContain("machines.previewTitle");

  await press(node, "common.cancel");
  expect(api.removeReplica).toHaveBeenCalledWith(report);
  expect(api.syncReplica).not.toHaveBeenCalled();
});

it("shows what a first sync would do before it does it", async () => {
  api.listReplicas.mockResolvedValue([replica]);
  const node = await open();
  await press(node, "machines.sync");
  expect(api.syncReplica.mock.calls).toEqual([[replica, [], true]]);
  await press(node, "machines.previewSync");
  expect(api.syncReplica).toHaveBeenLastCalledWith(report, [], false);
  expect(api.removeReplica).not.toHaveBeenCalled();
});

it("replaces only what the row shows", async () => {
  const row = { ...replica, last_synced_at: 1, differing: ["pdf", "docx"] };
  api.listReplicas.mockResolvedValue([row]);
  const node = await open();
  await press(node, "machines.replaceAll");
  expect(api.syncReplica.mock.calls).toEqual([[row, ["pdf", "docx"], false]]);
});
