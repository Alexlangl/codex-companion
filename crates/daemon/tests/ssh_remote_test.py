"""Remote protocol integration tests; every profile and credential is synthetic."""
import base64
import json
import pathlib
import sqlite3
import subprocess
import sys
import tempfile
import unittest
SCRIPT = pathlib.Path(sys.argv.pop(1)).read_text()

class RemoteSyncTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.temp.name) / 'codex'
        self.root.mkdir()
        self.original_config = "model_provider='old'\n[projects.'/work']\ntrust_level='trusted'\n"
        self.config = self.root / 'config.toml'
        self.config.write_text(self.original_config)
        self.auth = self.root / 'auth.json'
        self.original_auth = json.dumps({'tokens': {'account_id': 'same', 'access_token': 'fixture'}})
        self.auth.write_text(self.original_auth)
        self.db = sqlite3.connect(self.root / 'state_5.sqlite')
        self.db.executescript("CREATE TABLE threads(id TEXT,model_provider TEXT);INSERT INTO threads VALUES('one','old');")
        self.db.commit()
        self.rollout = self.root / 'sessions/rollout.jsonl'
        self.rollout.parent.mkdir()
        self.rollout.write_text('{"encrypted_content":"fixture-only"}\n')
    def tearDown(self):
        self.db.close()
        self.temp.cleanup()
    def call(self, operation, expected=True, script=SCRIPT, **kwargs):
        result = subprocess.run([sys.executable, '-c', script], input=json.dumps({'root': str(self.root), 'operation': operation, **kwargs}), text=True, capture_output=True, timeout=5)
        self.assertEqual(result.returncode == 0, expected, result.stderr)
        if expected: return json.loads(result.stdout)
        return result.stderr
    def payload(self):
        snapshot = self.call('preview')
        return dict(operationId='a123', auth=self.original_auth, config="model_provider='openai'\n[projects.'/work']\ntrust_level='trusted'\n", providerNamespace='openai', authHash=snapshot['authHash'], configHash=snapshot['configHash'])
    def test_apply_and_rollback_preserve_history_and_private_credentials(self):
        before = self.rollout.read_bytes()
        self.assertEqual(self.call('apply', **self.payload())['migratedRows'], 1)
        self.assertEqual(self.db.execute('SELECT model_provider FROM threads').fetchone()[0], 'openai')
        self.assertEqual(self.auth.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.rollout.read_bytes(), before)
        self.call('rollback', operationId='a123')
        self.assertEqual(self.db.execute('SELECT model_provider FROM threads').fetchone()[0], 'old')
        self.assertEqual(self.config.read_text(), self.original_config)
        self.assertEqual(self.auth.read_text(), self.original_auth)
    def test_stale_preview_and_different_account_are_rejected(self):
        payload = self.payload(); payload['authHash'] = 'stale'
        self.assertIn('changed', self.call('apply', expected=False, **payload))
        payload = self.payload(); payload['auth'] = json.dumps({'tokens': {'account_id': 'other'}})
        self.assertIn('another account', self.call('apply', expected=False, **payload))
        self.assertEqual(self.config.read_text(), self.original_config)
    def test_newer_remote_token_is_never_overwritten(self):
        def token(iat):
            claims = base64.urlsafe_b64encode(json.dumps({'iat': iat, 'sub': 'same-user'}).encode()).decode().rstrip('=')
            return 'header.' + claims + '.signature'
        self.auth.write_text(json.dumps({'tokens': {'account_id': 'same', 'access_token': token(200)}}))
        payload = self.payload(); payload['auth'] = json.dumps({'tokens': {'account_id': 'same', 'access_token': token(100)}})
        self.assertIn('newer', self.call('apply', expected=False, **payload))
    def test_failed_second_file_write_rolls_back_first_file_and_database(self):
        failing = SCRIPT.replace('write(config,new_config);write(auth,new_auth)', "write(config,new_config);raise RuntimeError('injected write failure')")
        self.call('apply', expected=False, script=failing, **self.payload())
        self.assertEqual(self.config.read_text(), self.original_config)
        self.assertEqual(self.auth.read_text(), self.original_auth)
        self.assertEqual(self.db.execute('SELECT model_provider FROM threads').fetchone()[0], 'old')
    def test_rollback_preserves_user_edit(self):
        self.call('apply', **self.payload())
        self.config.write_text("model='user-edited'\n")
        self.assertIn('refusing overwrite', self.call('rollback', expected=False, operationId='a123'))
        self.assertEqual(self.config.read_text(), "model='user-edited'\n")
    def test_explicit_external_sqlite_directory(self):
        external = pathlib.Path(self.temp.name) / 'external'
        external.mkdir()
        other = sqlite3.connect(external / 'state_5.sqlite')
        other.executescript("CREATE TABLE threads(id TEXT,model_provider TEXT);INSERT INTO threads VALUES('external','old');")
        other.commit()
        self.config.write_text('sqlite_home=' + json.dumps(str(external)) + '\n' + self.original_config)
        payload = self.payload(); payload['config'] = 'sqlite_home=' + json.dumps(str(external)) + '\n' + payload['config']
        self.call('apply', **payload)
        self.assertEqual(other.execute('SELECT model_provider FROM threads').fetchone()[0], 'openai')
        self.assertEqual(self.db.execute('SELECT model_provider FROM threads').fetchone()[0], 'old')
        self.call('rollback', operationId='a123')
        self.assertEqual(other.execute('SELECT model_provider FROM threads').fetchone()[0], 'old')
        other.close()

if __name__ == '__main__': unittest.main()
