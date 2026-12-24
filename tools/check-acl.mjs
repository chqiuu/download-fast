#!/usr/bin/env node
// Tauri 2 会拦截未列入 AppManifest 或 capability 的自定义命令。
// 此检查防止新增/重命名命令后再次出现运行时 "not allowed by ACL"。
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const read = (relativePath) => readFileSync(join(root, relativePath), "utf8");
const withoutComments = (text) => text.replace(/\/\/.*$/gm, "");

const source = withoutComments(read("src-tauri/src/lib.rs"));
const handlerBlock = source.match(/tauri::generate_handler!\[([\s\S]*?)\]/);
if (!handlerBlock) throw new Error("src-tauri/src/lib.rs 中找不到 generate_handler 命令列表");
const handlers = [...handlerBlock[1].matchAll(/\b[a-z][a-z0-9_]*\b/g)].map((match) => match[0]);

const buildSource = withoutComments(read("src-tauri/build.rs"));
const manifestBlock = buildSource.match(/AppManifest::new\(\)\.commands\(&\[([\s\S]*?)\]\)/);
if (!manifestBlock) throw new Error("src-tauri/build.rs 中找不到 AppManifest 命令列表");
const manifest = [...manifestBlock[1].matchAll(/"([a-z][a-z0-9_]*)"/g)].map((match) => match[1]);

const capability = JSON.parse(read("src-tauri/capabilities/default.json"));
const allowed = new Set(capability.permissions.filter((permission) => permission.startsWith("allow-")));
const expected = handlers.map((command) => `allow-${command.replaceAll("_", "-")}`);
const missingFromManifest = handlers.filter((command) => !manifest.includes(command));
const missingFromCapability = expected.filter((permission) => !allowed.has(permission));
const unknownInManifest = manifest.filter((command) => !handlers.includes(command));
const unknownInCapability = [...allowed].filter((permission) => !expected.includes(permission));
const duplicate = (items) => [...new Set(items.filter((item, index) => items.indexOf(item) !== index))];
const problems = [
  ...missingFromManifest.map((command) => `build.rs 缺少命令：${command}`),
  ...unknownInManifest.map((command) => `build.rs 包含未注册命令：${command}`),
  ...missingFromCapability.map((permission) => `default.json 缺少权限：${permission}`),
  ...unknownInCapability.map((permission) => `default.json 包含未知权限：${permission}`),
  ...duplicate(handlers).map((command) => `generate_handler 重复注册：${command}`),
  ...duplicate(manifest).map((command) => `build.rs 重复声明：${command}`),
  ...duplicate(expected).map((permission) => `default.json 重复声明：${permission}`),
];

if (problems.length > 0) {
  console.error(problems.join("\n"));
  process.exit(1);
}
console.log(`ACL 检查通过：${handlers.length} 个命令在 generate_handler、build.rs 与 default.json 中完全一致。`);
