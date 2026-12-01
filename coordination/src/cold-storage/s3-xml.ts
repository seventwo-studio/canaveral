import { markerKey, pageSize, storeError, validKey } from "./store-common.ts";
import type { ColdObjectPage } from "../protocol/cold-storage.ts";

interface Element { name: string; text: string; children: Element[] }

function invalid(): never {
  throw storeError("unavailable", "Malformed cold storage XML response.");
}

function textValue(raw: string): string {
  let index = 0;
  let result = "";
  for (const match of raw.matchAll(/&(?:amp|lt|gt|quot|apos|#[0-9]+|#x[0-9a-fA-F]+);/g)) {
    const plain = raw.slice(index, match.index);
    if (plain.includes("&")) invalid();
    const entity = match[0].slice(1, -1);
    const named: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'" };
    if (entity.startsWith("#")) {
      const point = entity.startsWith("#x") ? Number.parseInt(entity.slice(2), 16) : Number(entity.slice(1));
      if (!(point === 9 || point === 10 || point === 13 || point >= 0x20 && point <= 0xd7ff ||
          point >= 0xe000 && point <= 0xfffd || point >= 0x10000 && point <= 0x10ffff)) invalid();
      result += plain + String.fromCodePoint(point);
    } else result += plain + named[entity];
    index = match.index + match[0].length;
  }
  const tail = raw.slice(index);
  if (tail.includes("&")) invalid();
  return result + tail;
}

function parseXml(body: Buffer): Element {
  let source = new TextDecoder("utf-8", { fatal: true }).decode(body);
  if (/[\u0000-\u0008\u000b\u000c\u000e-\u001f\ufffe\uffff]/.test(source) || source.includes("]]>")) invalid();
  source = source.replace(/^[ \t\r\n]+|[ \t\r\n]+$/g, "");
  const declaration = /^<\?xml((?:\s+[A-Za-z][A-Za-z0-9_-]*\s*=\s*(?:"[^"<>]*"|'[^'<>]*'))+)\s*\?>/.exec(source);
  if (declaration) {
    const attributes = new Map<string, string>();
    for (const [, name, doubleQuoted, singleQuoted] of declaration[1]!.matchAll(
      /([A-Za-z][A-Za-z0-9_-]*)\s*=\s*(?:"([^"<>]*)"|'([^'<>]*)')/g)) {
      const value = doubleQuoted ?? singleQuoted;
      if (!name || value === undefined || attributes.has(name)) invalid();
      attributes.set(name, value);
    }
    if (attributes.get("version") !== "1.0" || (attributes.get("encoding") ?? "UTF-8").toUpperCase() !== "UTF-8" ||
        (attributes.has("standalone") && !["yes", "no"].includes(attributes.get("standalone")!))) invalid();
    source = source.slice(declaration[0].length).trimStart();
  }
  const tokens = /<\/?[A-Za-z][A-Za-z0-9]*(?: xmlns="http:\/\/s3\.amazonaws\.com\/doc\/2006-03-01\/")?\s*\/?>|[^<]+/gy;
  const stack: Element[] = [];
  let root: Element | undefined;
  while (tokens.lastIndex < source.length) {
    const token = tokens.exec(source)?.[0];
    if (!token) invalid();
    const parent = stack.at(-1);
    if (token.startsWith("</")) {
      if (!parent || token !== `</${parent.name}>` || parent.children.length && parent.text.trim()) invalid();
      stack.pop();
    } else if (token.startsWith("<")) {
      if ((!parent && root) || stack.length >= 5 || parent && token.includes(" xmlns=")) invalid();
      const element = { name: /^<([A-Za-z][A-Za-z0-9]*)/.exec(token)![1]!, text: "", children: [] };
      if (parent) parent.children.push(element);
      else root = element;
      if (!token.endsWith("/>")) stack.push(element);
    } else {
      if (!parent) {
        if (token.trim()) invalid();
      } else parent.text += textValue(token);
    }
  }
  if (!root || stack.length) invalid();
  return root;
}

function fields(element: Element, leaves: readonly string[], branches: readonly string[] = []): Map<string, string> {
  const values = new Map<string, string>();
  if (element.text.trim()) invalid();
  for (const child of element.children) {
    if (branches.includes(child.name)) continue;
    if (!leaves.includes(child.name) || child.children.length || values.has(child.name)) invalid();
    values.set(child.name, child.text);
  }
  return values;
}

export function s3ErrorCode(body: Buffer): string {
  const root = parseXml(body);
  if (root.name !== "Error") invalid();
  const code = fields(root, ["Code", "Message", "Key", "BucketName", "Resource", "RequestId", "HostId",
    "ArgumentName", "ArgumentValue", "Region", "Endpoint"]).get("Code");
  if (!code || !/^[A-Za-z0-9]+$/.test(code)) invalid();
  return code;
}

export function parseS3Page(body: Buffer, bucket: string, namespace: string, prefix: string, cursor?: string): ColdObjectPage {
  const root = parseXml(body);
  if (root.name !== "ListBucketResult") invalid();
  const values = fields(root, ["Name", "Prefix", "KeyCount", "MaxKeys", "IsTruncated",
    "ContinuationToken", "NextContinuationToken", "StartAfter", "Delimiter"], ["Contents"]);
  const contents = root.children.filter(child => child.name === "Contents");
  const next = values.get("NextContinuationToken");
  const truncated = values.get("IsTruncated");
  if (values.get("Name") !== bucket || values.get("Prefix") !== namespace + prefix ||
      values.get("MaxKeys") !== String(pageSize) || (values.has("KeyCount") && values.get("KeyCount") !== String(contents.length)) ||
      contents.length > pageSize || (truncated !== "true" && truncated !== "false") ||
      (truncated === "true" ? !next || !contents.length || next.length > 4096 || next === cursor : next !== undefined) ||
      values.has("StartAfter") || (values.get("Delimiter") ?? "") !== "" ||
      (values.has("ContinuationToken") && values.get("ContinuationToken") !== cursor)) invalid();
  const keys = new Set<string>();
  for (const entry of contents) {
    const data = fields(entry, ["Key", "LastModified", "ETag", "Size", "StorageClass", "ChecksumAlgorithm", "ChecksumType"], ["Owner"]);
    const owners = entry.children.filter(child => child.name === "Owner");
    if (owners.length > 1 || owners[0] && !fields(owners[0], ["ID", "DisplayName"]).get("ID")) invalid();
    const size = data.get("Size");
    if (!size || !/^\d+$/.test(size) || !Number.isSafeInteger(Number(size))) invalid();
    const fullKey = data.get("Key");
    if (!fullKey?.startsWith(namespace + prefix)) invalid();
    const key = fullKey.slice(namespace.length);
    if ((key !== markerKey && !validKey(key)) || keys.has(key)) invalid();
    keys.add(key);
  }
  return { keys: [...keys].filter(key => key !== markerKey), cursor: next ?? null };
}
