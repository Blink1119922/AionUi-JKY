// Deterministic fixture for Core's AGY ACP integration test.
"use strict";

const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const readline = require("node:readline");

const [events, coreBin, version, ...args] = process.argv.slice(2);
if (args.includes("--version")) {
  process.stdout.write("agy " + version + "\n");
  process.exit(0);
}
if (args[0] === "models") {
  process.stdout.write("gemini-3.6-flash-high\tGemini 3.6 Flash\n");
  process.exit(0);
}
if (args[0] !== "acp") {
  if (args.includes("-p")) {
    let helperOk = false;
    let slot = null;
    let transport = null;
    const hasRuntimeToken = Boolean(process.env.AIONUI_RUNTIME_TOKEN);
    if (coreBin && hasRuntimeToken) {
      const probe = spawnSync(coreBin, ["team", "context"], {
        encoding: "utf8",
        env: process.env,
        stdio: ["ignore", "pipe", "pipe"],
        timeout: 10000,
        windowsHide: true,
      });
      if (probe.status === 0 && probe.stdout) {
        const parsed = JSON.parse(probe.stdout);
        helperOk = parsed.success === true;
        slot = parsed.data?.slot_id ?? null;
        transport = parsed.data?.transport ?? null;
      }
    }
    fs.appendFileSync(
      events,
      JSON.stringify({ method: "legacy/turn", hasRuntimeToken, helperOk, slot, transport }) + "\n",
    );
    process.stdout.write(JSON.stringify({
      event: "init",
      conversation_id: "team-mcp-test-anchor-legacy",
      init: { cwd: ".", tools: [], permission_mode: "default" },
    }) + "\n");
    process.stdout.write(JSON.stringify({
      event: "result",
      result: {
        conversation_id: "team-mcp-test-anchor-legacy",
        status: "SUCCESS",
        response: "Legacy helper turn completed",
        num_turns: 1,
      },
    }) + "\n");
    process.exit(0);
  }
  process.exit(2);
}

function record(event) {
  fs.appendFileSync(events, JSON.stringify(event) + "\n");
}

function rpc(stream, frame) {
  stream.write(JSON.stringify({ jsonrpc: "2.0", ...frame }) + "\n");
}

let quickCancel;
let bridge;
let bridgeClosed;
let closing = false;
let sequence = 0;
const pendingMcp = new Map();
const pendingPermission = new Map();

function bridgeRequest(method, params = {}) {
  const id = ++sequence;
  return new Promise((resolve, reject) => {
    pendingMcp.set(id, { resolve, reject });
    rpc(bridge.stdin, { id, method, params });
  });
}

async function callTool(name, args = {}) {
  const result = await bridgeRequest("tools/call", { name, arguments: args });
  if (result.isError) throw new Error("Team tool failed: " + name);
  return JSON.parse(result.content[0].text);
}

async function closeBridge() {
  if (bridge) {
    const child = bridge;
    bridge = undefined;
    child.stdin.end();
    child.kill();
  }
  await bridgeClosed;
}

function rejectPendingMcp() {
  for (const entry of pendingMcp.values()) entry.reject(new Error("MCP fixture subprocess closed"));
  pendingMcp.clear();
}

async function initializeBridge(servers) {
  await closeBridge();
  const spec = servers.find(server => server.name === "aionui-team");
  if (!spec || closing) return false;
  bridge = spawn(spec.command, spec.args, {
    env: { ...process.env, ...Object.fromEntries(spec.env.map(({ name, value }) => [name, value])) },
    stdio: ["pipe", "pipe", "ignore"],
    windowsHide: true,
  });
  bridgeClosed = new Promise(resolve => bridge.once("close", () => {
    rejectPendingMcp();
    resolve();
  }));
  bridge.on("error", rejectPendingMcp);
  bridge.stdin.on("error", rejectPendingMcp);
  readline.createInterface({ input: bridge.stdout }).on("line", line => {
    const frame = JSON.parse(line);
    const entry = pendingMcp.get(frame.id);
    if (!entry) return;
    pendingMcp.delete(frame.id);
    if (frame.error) entry.reject(new Error("MCP fixture request failed"));
    else entry.resolve(frame.result);
  });
  await bridgeRequest("initialize", {
    protocolVersion: "2024-11-05",
    clientInfo: { name: "agy-fixture", version: "1" },
    capabilities: {},
  });
  rpc(bridge.stdin, { method: "notifications/initialized" });
  const list = await bridgeRequest("tools/list");
  return list.tools.some(tool => tool.name === "team_members")
    && Array.isArray(await callTool("team_members"));
}

function requestPermission(sessionId) {
  const id = "fixture-permission-" + ++sequence;
  return new Promise(resolve => {
    pendingPermission.set(id, resolve);
    rpc(process.stdout, {
      id,
      method: "session/request_permission",
      params: {
        sessionId,
        toolCall: { toolCallId: id, title: "Team task fixture", status: "pending", kind: "other" },
        options: [
          { optionId: "allow", name: "Allow", kind: "allow_once" },
          { optionId: "deny", name: "Deny", kind: "reject_once" },
        ],
      },
    });
  });
}

const session = {
  sessionId: "team-mcp-test-anchor",
  modes: { currentModeId: "default", availableModes: [{ id: "default", name: "Default" }] },
};

async function handle(frame) {
  const { id, method, params } = frame;
  const finish = result => rpc(process.stdout, { id, result });
  if (!method) {
    pendingPermission.get(id)?.(frame.result?.outcome?.optionId);
    pendingPermission.delete(id);
    return;
  }
  if (method === "initialize") {
    return finish({
      protocolVersion: 1,
      agentInfo: { name: "Antigravity fixture", version },
      agentCapabilities: { sessionCapabilities: { resume: {} } },
    });
  }
  if (method === "session/new" || method === "session/resume") {
    const mcp = await initializeBridge(params.mcpServers);
    const spec = params.mcpServers.find(server => server.name === "aionui-team");
    const slot = spec?.env.find(variable => variable.name === "TEAM_AGENT_SLOT_ID")?.value;
    const sessionId = params.sessionId || ("team-mcp-test-anchor-" + (slot ? slot + "-" + process.pid : "solo"));
    record({ method, mcp, slot, sessionId, pid: process.pid });
    return finish({ ...session, sessionId });
  }
  if (method === "session/cancel") {
    if (quickCancel) {
      quickCancel({ stopReason: "cancelled" });
      quickCancel = undefined;
      return;
    }
    record({ ignoredCancel: process.pid });
    return;
  }
  if (method === "session/prompt") {
    const prompt = params.prompt.filter(block => block.type === "text").map(block => block.text).join(" ");
    const guard = prompt.match(/guard-test-(quick|hang|leadHold|queuedLead|pauseTree|cancelTree|resumePause|resumeCancel|stall1|stall2|probe|before|after)/)?.[1];
    if (guard) {
      const tool = (sessionUpdate, status) => rpc(process.stdout, {
        method: "session/update",
        params: { sessionId: params.sessionId, update: {
          sessionUpdate, toolCallId: "fixture-tool", title: guard === "stall1" ? "Run team_task_create" : "Fixture wait", kind: "other", status,
        } },
      });
      if (guard === "quick") {
        quickCancel = finish;
        record({ guard, pid: process.pid });
        return;
      }
      if (["probe", "before", "after", "queuedLead", "resumePause", "resumeCancel"].includes(guard)) {
        record({ guard, pid: process.pid });
        return finish({ stopReason: "end_turn" });
      }
      tool("tool_call", "in_progress");
      if (guard === "leadHold") {
        record({ guard, pid: process.pid });
        const timer = setInterval(() => {
          if (!fs.existsSync(events + ".release")) return;
          clearInterval(timer);
          tool("tool_call_update", "completed");
          finish({ stopReason: "end_turn" });
        }, 100);
        return;
      }
      if (["hang", "pauseTree", "cancelTree"].includes(guard)) {
        if (guard !== "hang") {
          quickCancel = result => {
            tool("tool_call_update", "failed");
            record({ failedOnCancel: guard });
            finish(result); // Intentionally leave the live child behind.
          };
        }
        const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
        record({ guard, pid: process.pid, child: child.pid });
        return;
      }
      const tasks = await callTool("team_task_list");
      const task = tasks.find(t => t.status === "pending" && t.subject.startsWith("guard-test-"));
      if (!task) return finish({ stopReason: "end_turn" });
      await callTool("team_task_update", { task_id: task.id, status: "in_progress" });
      await callTool("team_task_update", { task_id: task.id, status: "completed" });
      // stall1 deliberately loses the Team tool completion frame.
      if (guard !== "stall1") tool("tool_call_update", "completed");
      record({ guard: task.subject.slice("guard-test-".length), pid: process.pid });
      // Leave the prompt unresolved with stdout open.
      return;
    }
    if (!prompt.includes("Fixture request for ")) {
      if (bridge) {
        const inbox = await callTool("team_read_messages");
        if (JSON.stringify(inbox).includes("Native MCP fixture delivery")) {
          record({ received: true });
        }
      }
      return finish({ stopReason: "end_turn" });
    }
    const choice = await requestPermission(params.sessionId);
    record({ permission: choice });
    if (choice === "allow") {
      const members = await callTool("team_members");
      await callTool("team_read_messages");
      const created = await callTool("team_task_create", { subject: "Native MCP fixture task" });
      await callTool("team_task_update", { task_id: created.task.task_id, status: "completed" });
      const tasks = await callTool("team_task_list");
      const worker = members.find(member => member.role === "teammate");
      if (worker) {
        await callTool("team_send_message", { to: worker.slot_id, message: "Native MCP fixture delivery" });
      }
      record({ tasks: tasks.length, members: members.length, changed: tasks.some(task => task.status === "completed") });
    }
    return finish({ stopReason: "end_turn" });
  }
  if (id !== undefined) finish({});
}

const input = readline.createInterface({ input: process.stdin });
input.on("line", line => {
  handle(JSON.parse(line)).catch(() => {
    record({ error: "fixture request failed" });
    process.exitCode = 1;
    input.close();
  });
});
input.on("close", async () => {
  closing = true;
  await closeBridge();
  process.exit(process.exitCode ?? 0);
});
