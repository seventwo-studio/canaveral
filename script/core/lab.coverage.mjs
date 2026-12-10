// The lab harness tests drive script/lab/lab against a stubbed limactl. Each
// platform job inventories its own run, so a test that exists on only one
// platform can supply coverage only for that platform's job.
export const nodeRuns = ['core/lab-linux', 'core/lab-macos'].map(job => ({
  job,
  command: 'node --test script/lab/lab.test.mjs',
  files: ['script/lab/lab.test.mjs'],
  target: 'lab',
  platformJob: true,
}));
