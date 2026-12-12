export const rustRuns = [{
  job: 'core/mcp',
  command: 'cargo test -p canaverald --locked --bin canaverald --test http mcp_',
  targets: ['canaverald-bin', 'http'],
}];

export function mcpTools(read) {
  return [...read('crates/canaverald/src/mcp/tools.rs')
    .matchAll(/^\s*(?:target_tool|tool)\(\s*"([a-z_]+)"/gm)]
    .map(match => match[1]);
}

export function derive(add, _rustMembers, read) {
  add('mcp-tool', mcpTools(read));
}
