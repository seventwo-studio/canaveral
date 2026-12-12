export const rustRuns = [{
  job: 'core/mcp',
  command: 'cargo test -p canaverald -p canaveral-cli --locked --bin canaveral --test http mcp_',
  targets: ['canaveral-bin', 'http'],
}];

export function mcpTools(read) {
  return [...read('crates/canaveral-cli/src/mcp/tools.rs')
    .matchAll(/^\s*(?:target_tool|tool)\(\s*"([a-z_]+)"/gm)]
    .map(match => match[1]);
}

export function derive(add, _rustMembers, read) {
  add('mcp-tool', mcpTools(read));
}
