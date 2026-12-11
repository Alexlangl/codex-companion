# Executed over an authenticated OpenSSH channel. All secrets arrive on stdin.
import os, sys, json, hashlib, tempfile, pathlib, sqlite3, time, base64, tomllib
p = json.load(sys.stdin)
root = pathlib.Path(p['root'])
if not root.is_absolute() or root == pathlib.Path('/') or '..' in root.parts: raise RuntimeError('invalid profile path')
if root.is_symlink(): raise RuntimeError('profile symlinks are not supported')
root = root.resolve()
config = root / 'config.toml'
auth = root / 'auth.json'
def read(path):
    if path.is_symlink(): raise RuntimeError('refusing symlink file')
    if not path.exists(): return None
    if path.stat().st_size > 4*1024*1024: raise RuntimeError('profile file too large')
    return path.read_text()
def digest(text): return hashlib.sha256((text or '').encode()).hexdigest()
def write(path, text):
    if text is None:
        if path.exists(): path.unlink()
        return
    fd, temp = tempfile.mkstemp(prefix='.companion-', dir=path.parent)
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd,'w') as file:
            file.write(text); file.flush(); os.fsync(file.fileno())
        os.replace(temp,path)
    finally:
        if os.path.exists(temp): os.unlink(temp)
def identity(text):
    if not text: return None
    value=json.loads(text); tokens=value.get('tokens',value.get('credentials',value))
    aid=tokens.get('account_id') or tokens.get('chatgpt_account_id') or value.get('account_id')
    if aid:
        subject=''
        try:
            token=tokens.get('id_token') or tokens.get('access_token','')
            part=token.split('.')[1]
            claims=json.loads(base64.urlsafe_b64decode(part+'='*(-len(part)%4)))
            subject=claims.get('sub','')
        except Exception: pass
        return 'oauth:'+str(aid)+':'+str(subject)
    key=value.get('OPENAI_API_KEY') or value.get('api_key')
    if key: return 'key:'+digest(key)
    return None
def issued(text):
    try:
        value=json.loads(text); token=value.get('tokens',value).get('access_token','')
        part=token.split('.')[1]; return int(json.loads(base64.urlsafe_b64decode(part+'='*(-len(part)%4))).get('iat',0))
    except Exception: return 0
def database(text):
    conf=tomllib.loads(text or '')
    path=conf.get('sqlite_home') or os.environ.get('CODEX_SQLITE_HOME')
    if path:
        base=pathlib.Path(path).expanduser()
        if not base.is_absolute(): base=(root if conf.get('sqlite_home') else pathlib.Path.cwd())/base
        return base/'state_5.sqlite'
    nested=root/'sqlite/state_5.sqlite'
    return nested if nested.exists() else root/'state_5.sqlite'
def history_exists(text):
    db=database(text)
    if db.exists():
        conn=sqlite3.connect('file:'+str(db)+'?mode=ro',uri=True)
        try:
            if conn.execute("SELECT 1 FROM sqlite_master WHERE name='threads'").fetchone():
                if conn.execute('SELECT 1 FROM threads LIMIT 1').fetchone(): return True
        finally: conn.close()
    return any(path.exists() and any(path.iterdir()) for path in [root/'sessions',root/'archived_sessions'])
def origin(text):
    conf=tomllib.loads(text or '')
    provider=conf.get('model_provider','openai')
    if provider=='openai': return 'https://api.openai.com/v1'
    return conf.get('model_providers',{}).get(provider,{}).get('base_url','').rstrip('/')
def snapshot():
    c,a=read(config),read(auth)
    return {'config':c or '', 'configHash':digest(c),'authHash':digest(a),'identity':identity(a), 'issuedAt':issued(a), 'hasHistory':history_exists(c),'origin':origin(c)}
operation=p['operation']
if operation=='check':
    print(json.dumps({'connected':True,'pythonVersion':sys.version.split()[0], 'profileExists':root.exists()}));sys.exit(0)
if operation=='preview': print(json.dumps(snapshot()));sys.exit(0)
root.mkdir(mode=0o700,parents=True,exist_ok=True)
lock=root/'.companion-sync.lock'
import fcntl
if lock.is_symlink(): raise RuntimeError('lock symlink is not supported')
with open(lock,'a') as guard:
    os.chmod(lock,0o600); fcntl.flock(guard,fcntl.LOCK_EX)
    backup=root/'backups/companion-ssh'
    if backup.is_symlink() or backup.parent.is_symlink(): raise RuntimeError('backup symlink is not supported')
    backup.mkdir(mode=0o700,parents=True,exist_ok=True);os.chmod(backup,0o700)
    operation_id=p['operationId']
    if not operation_id.isalnum(): raise RuntimeError('invalid operation id')
    record=backup/(operation_id+'.json')
    if operation=='apply':
        current=snapshot()
        if current['configHash']!=p['configHash'] or current['authHash']!=p['authHash']: raise RuntimeError('remote changed since preview')
        new_auth=p['auth'];new_config=p['config'];tomllib.loads(new_config)
        same_identity=current['identity'] is not None and current['identity']==identity(new_auth)
        if not same_identity: same_identity=bool(read(auth)) and digest(read(auth))==digest(new_auth)
        if current['hasHistory'] and not same_identity: raise RuntimeError('history belongs to another account; choose an isolated profile')
        if current['hasHistory'] and (current['identity'] or '').startswith('key:') and current['origin']!=origin(new_config): raise RuntimeError('history belongs to another account origin')
        if current['identity']==identity(new_auth) and current['issuedAt']>issued(new_auth): raise RuntimeError('remote credentials are newer')
        original_config,original_auth=read(config),read(auth)
        db_path=database(original_config); db=None; rows=[]
        if db_path.exists():
            if db_path.is_symlink(): raise RuntimeError('database symlink is not supported')
            db=sqlite3.connect(db_path,timeout=1);db.execute('BEGIN IMMEDIATE')
            columns={r[1] for r in db.execute('PRAGMA table_info(threads)')}
            if {'id','model_provider'}.issubset(columns): rows=db.execute('SELECT id,model_provider FROM threads WHERE model_provider<>?',(p['providerNamespace'],)).fetchall()
        saved={'config':original_config,'auth':original_auth,'writtenConfig':digest(new_config),'writtenAuth':digest(new_auth),'database':str(db_path),'rows':rows,'namespace':p['providerNamespace'],'applied':True,'databaseIdentity':list((db_path.stat().st_dev,db_path.stat().st_ino)) if db_path.exists() else None}
        write(record,json.dumps(saved))
        try:
            write(config,new_config);write(auth,new_auth)
            if db:
                for tid,old in rows: db.execute('UPDATE threads SET model_provider=? WHERE id=? AND model_provider=?',(p['providerNamespace'],tid,old))
                db.commit()
        except Exception:
            if db: db.rollback()
            write(config,original_config);write(auth,original_auth)
            saved['applied']=False;write(record,json.dumps(saved));raise
        finally:
            if db: db.close()
        print(json.dumps({'applied':True,'operationId':operation_id,'migratedRows':len(rows)}))
    elif operation=='rollback':
        saved=json.loads(read(record) or '{}')
        if not saved.get('applied'): raise RuntimeError('no applied operation to restore')
        if digest(read(config))!=saved['writtenConfig'] or digest(read(auth))!=saved['writtenAuth']: raise RuntimeError('remote files were changed; refusing overwrite')
        db=None
        if saved['rows']:
            database_path=pathlib.Path(saved['database'])
            if database_path.is_symlink() or list((database_path.stat().st_dev,database_path.stat().st_ino))!=saved['databaseIdentity']: raise RuntimeError('remote database changed')
            db=sqlite3.connect(saved['database'],timeout=1);db.execute('BEGIN IMMEDIATE')
            for tid,old in saved['rows']:
                current=db.execute('SELECT model_provider FROM threads WHERE id=?',(tid,)).fetchone()
                if current and current[0]!=saved['namespace']: db.rollback();raise RuntimeError('remote history changed')
                db.execute('UPDATE threads SET model_provider=? WHERE id=?',(old,tid))
        written_config,written_auth=read(config),read(auth)
        try:
            write(config,saved['config']);write(auth,saved['auth'])
            if db: db.commit()
        except Exception:
            if db: db.rollback()
            write(config,written_config);write(auth,written_auth);raise
        else:
            saved['applied']=False;write(record,json.dumps(saved))
        finally:
            if db: db.close()
        print(json.dumps({'applied':False,'operationId':operation_id,'migratedRows':len(saved['rows'])}))
    else: raise RuntimeError('unknown operation')
