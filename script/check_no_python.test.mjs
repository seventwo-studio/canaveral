import assert from 'node:assert/strict';
import test from 'node:test';
import { violations } from './check_no_python.mjs';

test('dependency scanner distinguishes Swift imports from embedded interpreter source',()=>{
 const nativeImport = ['im','port'].join('') + ' os';
 const interpreter = ['py','thon'].join('');
 assert.deepEqual(violations('Helper.swift', nativeImport + '\nimport struct OSLog.Logger'), []);
 assert.ok(violations('Helper.swift', ['im', 'port socket'].join('')).includes('embedded interpreter source'));
 assert.ok(violations('tool.' + ['p','y'].join(''), nativeImport).includes('embedded interpreter source'));
 const heredoc = [interpreter + " <<'SOURCE'", nativeImport, 'SOURCE'];
 assert.ok(violations('build.sh', heredoc.join('\n')).length);
 assert.ok(violations('Helper.swift', heredoc.join('\n')).length);
 assert.ok(violations('Helper.swift', ['let recipe = #"""', interpreter + " <<'SOURCE'", nativeImport, 'SOURCE', '"""#'].join('\n')).length);
});
