#!/usr/bin/env python3
"""Compare QEMU and remu VirtIO-fs on the same CephFS mount and Alpine image."""
import json
import re
import statistics
import subprocess
import time
import urllib.error
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

BASE='http://127.0.0.1:8080'
TOKEN=open('/var/lib/remu/api.token').read().strip()
OUT='/tmp/cephfs-virtiofs-qemu-remu-results.json'
ROOT='/mnt/remu-share'
APPEND='quiet root=UUID=07647992-cbd0-4764-b30c-0582996fa05f rootfstype=ext4 console=ttyS0,115200n8'
results=[]

def api(method,path,data=None,node=None):
 headers={'Authorization':'Bearer '+TOKEN}
 if node:headers['X-Remu-Target-Node']=node
 if isinstance(data,dict):
  data=json.dumps(data).encode();headers['Content-Type']='application/json'
 request=urllib.request.Request(BASE+path,data=data,headers=headers,method=method)
 with urllib.request.urlopen(request,timeout=30) as response:
  raw=response.read()
  if '/console' in path and method=='GET':
   return raw.decode(errors='replace'),int(response.headers['X-Remu-Console-Offset'])
  return json.loads(raw) if raw else None

class Qemu:
 def __init__(self,node):
  self.node=node
  cmd=['python3','-u','/tmp/qemu-vfs-worker-diagnose.py',node]
  if node=='node-b':cmd=['ssh','-T','mkkim@10.1.0.10',*cmd]
  self.proc=subprocess.Popen(cmd,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,bufsize=1)
  ready=self._read()
  if ready.get('ready')!=node:raise RuntimeError(f'QEMU {node}: {ready}')
  print(f'QEMU {node} ready pid={ready["pid"]}',flush=True)
 def _read(self):
  line=self.proc.stdout.readline()
  if not line:raise RuntimeError(f'QEMU {self.node} exited: {self.proc.stderr.read()[-1200:]}')
  return json.loads(line)
 def run(self,command,timeout=180):
  self.proc.stdin.write(json.dumps({'command':command,'timeout':timeout})+'\n')
  self.proc.stdin.flush()
  reply=self._read()
  self.last_log=reply.get('log','')
  if 'error' in reply:raise RuntimeError(f'QEMU {self.node}: {reply["error"]}')
  return reply['seconds']
 def stop(self):
  if self.proc.poll() is None:
   self.proc.stdin.write('{"stop":true}\n');self.proc.stdin.flush()
   try:self.proc.wait(timeout=15)
   except subprocess.TimeoutExpired:self.proc.kill();self.proc.wait()
  print(f'QEMU {self.node} stopped',flush=True)

class Remu:
 def __init__(self,node):
  self.node=node
  self.offset=0
  boot={'disk':'/tmp/remu-cephfs-qemu-bench/remu.img','disk_controller':'virtio-blk',
        'kernel':'/tmp/remu-cephfs-qemu-bench/cephfs-vmlinuz-virt','initrd':'/tmp/remu-cephfs-qemu-bench/cephfs-initramfs-virt',
        'append':APPEND,'nic':'virtio-net','no_network':True,
        'memory_mib':1024,'cpus':1,'shared_folder':'remu-share'}
  self.vm=api('POST','/v1/vms',{'name':f'cephfs-compare-{node}-{uuid.uuid4().hex[:6]}','boot':boot},node)['id']
  self._until(r'[#] ',180)
  mount='modprobe virtiofs && mkdir -p /mnt/remu-share && mount -t virtiofs remu-share /mnt/remu-share'
  self.run(mount,60)
  print(f'remu {node} ready vm={self.vm}',flush=True)
 def _until(self,pattern,timeout):
  end=time.monotonic()+timeout;log=''
  while time.monotonic()<end:
   try:text,offset=api('GET',f'/v1/vms/{self.vm}/console?offset={self.offset}')
   except urllib.error.HTTPError as error:
    if error.code==404 and api('GET',f'/v1/vms/{self.vm}')['state']=='starting':
     time.sleep(.005);continue
    raise
   self.offset=offset;log+=text
   match=re.search(pattern,log)
   if match:return log,match
   time.sleep(.005)
  raise RuntimeError(f'remu {self.node} timeout: {log[-1200:]}')
 def run(self,command,timeout=180):
  tag=uuid.uuid4().hex[:12]
  line=f'{command}; r=$?; printf "\\n__END_{tag}__:%s\\n" "$r"\n'
  start=time.monotonic()
  api('POST',f'/v1/vms/{self.vm}/console',line.encode())
  log,match=self._until(r'\n__END_'+tag+r'__:(\d+)',timeout)
  self.last_log=log
  elapsed=round(time.monotonic()-start,3)
  if match.group(1)!='0':raise RuntimeError(f'remu {self.node}: {command}: {log[-1200:]}')
  return elapsed
 def stop(self):
  api('POST',f'/v1/vms/{self.vm}/stop',{})
  print(f'remu {self.node} stopping vm={self.vm}',flush=True)



import os
results=[]
def run_timed(client,backend,node,test,command,round_number):
 timed="a=$(cut -d' ' -f1 /proc/uptime | tr -d '.'); "+command+"; r=$?; b=$(cut -d' ' -f1 /proc/uptime | tr -d '.'); echo __GUEST_MS__:$(( (b-a)*10 )); test $r -eq 0"
 host=client.run(timed)
 m=re.search(r'__GUEST_MS__:(\d+)',client.last_log)
 if not m:raise RuntimeError('guest time marker absent: '+client.last_log[-500:])
 row={'backend':backend,'node':node,'test':test,'round':round_number,'host_ms':round(host*1000),'guest_ms':int(m.group(1))}
 results.append(row)
 Path('/tmp/remu-cephfs-qemu-bench/results.json').write_text(json.dumps(results,indent=2))
 print(json.dumps(row),flush=True)
for node in ('node-a','node-b'):
 clients={}
 try:
  clients['qemu']=Qemu(node)
  clients['remu']=Remu(node)
  for i in range(1,4):
   for backend in (('qemu','remu') if i%2 else ('remu','qemu')):
    c=clients[backend]
    root='/mnt/remu-share'
    file=f'{root}/ioeventfd-{backend}-{node}'
    run_timed(c,backend,node,'noop',':',i)
    run_timed(c,backend,node,'write32',f'dd if=/dev/zero of={file} bs=1M count=32 conv=fsync 2>/dev/null',i)
    run_timed(c,backend,node,'read32',f'dd if={file} of=/dev/null bs=1M 2>/dev/null',i)
    tiny=f'{root}/ioeventfd-tiny-{backend}-{node}-{i}'
    run_timed(c,backend,node,'tiny50',f'j=0; while [ $j -lt 50 ]; do printf x > {tiny}-$j; sync {tiny}-$j; j=$((j+1)); done',i)
    run_timed(c,backend,node,'tiny50_read_delete',f'j=0; while [ $j -lt 50 ]; do cat {tiny}-$j >/dev/null; rm {tiny}-$j; j=$((j+1)); done',i)
    c.run(f'rm {file}')
 finally:
  for c in clients.values():
   try:c.stop()
   except Exception as e:print('stop failed',e,flush=True)
print('DONE')
for node in ('node-a','node-b'):
 for test in ('noop','write32','read32','tiny50','tiny50_read_delete'):
  for backend in ('qemu','remu'):
   rows=[r for r in results if r['node']==node and r['test']==test and r['backend']==backend]
   print(node,test,backend,'guest',statistics.median(r['guest_ms'] for r in rows),'host',statistics.median(r['host_ms'] for r in rows),flush=True)
