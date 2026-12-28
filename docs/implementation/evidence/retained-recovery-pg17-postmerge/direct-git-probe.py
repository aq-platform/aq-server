import subprocess,tempfile,pathlib,socket,json,uuid,time,os
with tempfile.TemporaryDirectory() as d:
 p=pathlib.Path(d); remote=p/'remote.git'
 subprocess.run(['/usr/local/bin/git','init','--bare','--initial-branch=main',str(remote)],check=True,stdout=subprocess.DEVNULL)
 subprocess.run(['/usr/local/bin/git','clone',str(remote),str(p/'seed')],check=True,capture_output=True)
 env=os.environ|dict(GIT_AUTHOR_NAME='Fixture',GIT_COMMITTER_NAME='Fixture',GIT_AUTHOR_EMAIL='fixture@example.test',GIT_COMMITTER_EMAIL='fixture@example.test')
 (p/'seed/source').write_text('initial\n')
 for a in [['add','.'],['commit','-m','initial'],['push','origin','HEAD:main']]:subprocess.run(['/usr/local/bin/git',*a],cwd=p/'seed',env=env,check=True,capture_output=True)
 child=subprocess.Popen(['/tmp/aq-git-target/debug/aq-git','--state-dir',str(p/'state'),'--git-executable','/usr/local/bin/git','--listen',str(p/'git.sock'),'serve'])
 try:
  for _ in range(500):
   if (p/'git.sock').exists():
    try:
     check=socket.socket(socket.AF_UNIX);check.connect(str(p/'git.sock'));check.close();break
    except ConnectionRefusedError: pass
   time.sleep(.01)
  repo=str(uuid.uuid4())
  for operation,params in [('capabilities',{}),('repo.register',dict(identity='qualification',mode='central',remote_url=str(remote),allow_file_transport=True,allowed_refs=['refs/heads/main'],allowed_targets=['refs/heads/main'])),('repo.retain_ref',{'ref':'refs/heads/main'}),('repo.retain_ref',{'ref':'refs/heads/main'})]:
   ident=str(uuid.uuid4()); req=dict(protocol_version=1,request_id=ident,operation_id=ident,operation=operation,repository_id=repo,expected_binding_generation=0 if operation=='repo.register' else 1,params=params)
   s=socket.socket(socket.AF_UNIX);s.connect(str(p/'git.sock'));s.sendall(json.dumps(req).encode()+b'\n');reply=json.loads(s.makefile('rb').readline());s.close()
   print(json.dumps(dict(request=req,response=reply)))
   if operation=='repo.retain_ref': time.sleep(1.05)
 finally:
  child.terminate();print('owner_exit',child.wait())
