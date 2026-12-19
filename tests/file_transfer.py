#!/usr/bin/env python3
"""Live file exchange test on a disposable Linux KVM controller/worker."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import http.cookiejar
import json
import os
import subprocess
import tempfile
import threading
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from alpine import Rig, copy, expect, port, wait


def test(args, directory):
    rig=Rig(args,directory)
    volumes=rig.state/"volumes"
    volumes.mkdir(parents=True)
    copy(args.container_base,volumes/"container-base.raw")
    headers={}
    vm=None
    web_process=None

    def call(method,path,body=None,status=200,raw=False,actor=None):
        auth={"Authorization":"Bearer "+rig.token.read_text().strip(),**(headers if actor is None else actor)}
        if isinstance(body,dict):
            body=json.dumps(body).encode()
            auth["Content-Type"]="application/json"
        elif body is not None:
            auth["Content-Type"]="application/octet-stream"
        req=urllib.request.Request(rig.address+"/v1/"+path,method=method,headers=auth,data=body)
        try:
            response=urllib.request.urlopen(req,timeout=90)
        except urllib.error.HTTPError as error:
            response=error
        with response:
            data=response.read()
            expect(response.status in (status if isinstance(status,tuple) else (status,)),f"{method} {path}: {response.status} {data[:500]!r}")
            if isinstance(status,tuple):
                return response.status
            return data if raw else json.loads(data or b"null")

    def path_query(path):
        return "?"+urllib.parse.urlencode({"path":path})

    def status_is(requested,mounted):
        value=call("GET",f"vms/{vm}/transfer")
        return value["available"] and value["requested"]==requested and value["mounted"]==mounted

    def serial():
        return rig.call(f"/{vm}/console?port=1",raw=True)[0]

    def browser_call(session, method, path, body=None, status=200, raw=False, group=None):
        client, csrf=session
        auth={"X-CSRF-Token":csrf}
        if group:
            auth.update({"X-Remu-Group-Mode":"true","X-Remu-View-Group":group})
        if isinstance(body,dict):
            body=json.dumps(body).encode()
            auth["Content-Type"]="application/json"
        elif body is not None:
            auth["Content-Type"]="application/octet-stream"
        request=urllib.request.Request(web_address+"/api/"+path,method=method,headers=auth,data=body)
        try:
            response=client.open(request,timeout=90)
        except urllib.error.HTTPError as error:
            response=error
        with response:
            data=response.read()
            expect(response.status in (status if isinstance(status,tuple) else (status,)),f"browser {method} {path}: {response.status} {data[:500]!r}")
            if isinstance(status,tuple): return response.status
            return data if raw else json.loads(data or b"null")

    def login(username):
        client=urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
        result=browser_call((client,""),"POST","auth/login",{"username":username,"password":password})
        return (client,result["csrf"]),result["user"]["principal"]

    try:
        rig.start_server()
        if args.group:
            owner_id,peer_id="owner","peer"
            if args.admin:
                web_address=f"http://127.0.0.1:{port()}"
                password="file-transfer-test-password"
                env=dict(os.environ)
                env.pop("REMU_DATABASE_URL",None)
                command=[str(args.admin),"--db",str(rig.directory/"admin.db")]
                subprocess.run([*command,"--username","admin","create-admin"],input=password,text=True,check=True,env=env)
                web_process=subprocess.Popen([*command,"--listen",web_address.removeprefix("http://"),"--remu-url",rig.address,
                    "--token-file",str(rig.token),"--secure-cookie=false","--web-dir",str(Path(__file__).resolve().parents[1]/"admin-ui/web/dist")],env=env)

                def web_ready():
                    try:
                        return browser_call((urllib.request.build_opener(),""),"GET","auth/me",status=401) is not None
                    except OSError:
                        return False

                wait(web_ready,"web management service unavailable",20)
                admin_session,_=login("admin")
                for name in ("owner","peer"):
                    browser_call(admin_session,"POST","users",{"username":name,"display_name":name,"role":"viewer","password":password},201)
                owner_session,owner_id=login("owner")
                peer_session,peer_id=login("peer")
            admin={"X-Remu-Actor":"admin","X-Remu-Role":"admin"}
            limits={"cpus":4,"memory_mib":4096,"disk_bytes":16<<30,"vms":2}
            group=call("POST","groups",{"name":"file-transfer-test","limits":limits},201,actor=admin)["id"]
            recipient=call("POST","groups",{"name":"file-transfer-recipient","limits":limits},201,actor=admin)["id"]
            call("PUT",f"groups/{group}/members/{owner_id}",{"role":"member"},204,actor=admin)
            call("PUT",f"groups/{recipient}/members/{peer_id}",{"role":"member"},204,actor=admin)
            headers.update({"X-Remu-Actor":owner_id,"X-Remu-Role":"user","X-Remu-Group":group,"X-Remu-View-Group":group,"X-Remu-Visibility":"group"})
            peer={"X-Remu-Actor":peer_id,"X-Remu-Role":"user","X-Remu-Group":recipient,"X-Remu-View-Group":recipient}

            def user_transfer(method,path,body=None,status=200,raw=False,actor=None):
                if args.admin:
                    session,selected=(peer_session,recipient) if actor is peer else (owner_session,group)
                    # Downloads use a regular browser link, without custom request headers.
                    selected=None if method=="GET" and raw else selected
                    return browser_call(session,method,"remu/"+path,body,status,raw,selected)
                return call(method,path,body,status,raw,actor)
        workload='''echo REMU_FILE_BOOT
previous=off
while true; do
    if grep -q 'remu-transfer /mnt/remu-transfer virtiofs ' /proc/mounts; then
        if [ "$previous" != on ]; then echo REMU_FILE_MOUNTED; previous=on; fi
        for n in 1 2; do
            if [ -f "/mnt/remu-transfer/folder/input$n.bin" ] && [ ! -f "/mnt/remu-transfer/folder/output$n.bin" ]; then
                cat "/mnt/remu-transfer/folder/input$n.bin" > "/mnt/remu-transfer/folder/output$n.bin" &&
                chmod 640 "/mnt/remu-transfer/folder/output$n.bin" && sync && echo "REMU_FILE_COPIED_$n"
            fi
        done
    else
        if [ "$previous" != off ]; then echo REMU_FILE_UNMOUNTED; previous=off; fi
    fi
    sleep 1
done'''
        spec={"kind":"vm","node":"alpine","name":"local-transfer-test","image":{"image":args.image,"size_bytes":4<<30},
              "cpus":1,"memory_mib":512,"file_transfer":True,
              "autostart":{"enabled":True,"container":True,"entrypoint":["/bin/sh","-c"],"command":[workload]}}
        job=call("POST","container-jobs",spec,202)
        def created():
            current=call("GET","container-jobs/"+job["id"])
            if current["state"]=="failed": raise AssertionError(current)
            return current if current["state"]=="complete" else None
        complete=wait(created,"container VM creation timed out",180)
        vm=complete["vm_id"]
        wait(lambda:"REMU_FILE_BOOT" in serial(),"guest did not boot",120)
        expect(status_is(False,False),"transfer should initially be detached")
        base=f"vms/{vm}/transfer"
        call("POST",base+"/files",{"path":"folder"},201)
        call("PUT",base+"/file"+path_query("empty.txt"),b"",201)
        expect(call("GET",base+"/file"+path_query("empty.txt"),raw=True)==b"","empty file differs")
        call("GET",base+"/files"+path_query("../"),status=400)
        if args.group:
            call("GET",base,status=404,actor={"X-Remu-Actor":"stranger","X-Remu-Role":"user"})
            call("PUT",f"resources/vm/{vm}/shares/{recipient}",{"permission":"view"},204)
            user_transfer("GET",base+"/files"+path_query("folder"),status=403,actor=peer)
            call("PUT",f"resources/vm/{vm}/shares/{recipient}",{"permission":"use"},204)
            call("PUT",base,{"attached":True})
            wait(lambda:status_is(True,True),"guest mount did not complete",75)

            def parallel(tasks):
                barrier=threading.Barrier(len(tasks))

                def run(task):
                    barrier.wait(timeout=10)
                    return task()

                with ThreadPoolExecutor(max_workers=len(tasks)) as pool:
                    return list(pool.map(run,tasks))

            owner_data=b"owner\x00\xff"*(3<<20)
            peer_data=b"peer\xfe\x00"*(3<<20)
            owner_path=base+"/file"+path_query("folder/owner.bin")
            peer_path=base+"/file"+path_query("folder/peer.bin")
            parallel([lambda:user_transfer("PUT",owner_path,owner_data,201),
                      lambda:user_transfer("PUT",peer_path,peer_data,201,actor=peer)])
            downloads=parallel([lambda:user_transfer("GET",peer_path,raw=True),
                                lambda:user_transfer("GET",owner_path,raw=True,actor=peer)])
            expect(downloads==[peer_data,owner_data],"concurrent cross-user file bytes differ")
            for actor in (headers,peer):
                listing=user_transfer("GET",base+"/files"+path_query("folder"),actor=actor)
                expect({item["name"] for item in listing}=={"owner.bin","peer.bin"},"shared directory listing differs")
            conflict_path=base+"/file"+path_query("folder/same-name.bin")
            results=parallel([lambda:user_transfer("PUT",conflict_path,owner_data,(201,409)),
                              lambda:user_transfer("PUT",conflict_path,peer_data,(201,409),actor=peer)])
            expect(sorted(results)==[201,409],f"expected one concurrent upload to succeed: {results}")
            expect(user_transfer("GET",conflict_path,raw=True,actor=peer)==(owner_data if results[0]==201 else peer_data),"same-name upload overwrote the winner")
            expect(not any((rig.state/"file-transfers"/vm/"uploads").iterdir()),"temporary upload files remain")
            call("PUT",base,{"attached":False})
            wait(lambda:status_is(False,False),"guest unmount did not complete",75)
            print("PASS two distinct users, concurrent uploads and cross-downloads, shared listing, access rights and same-name conflict",flush=True)
        for n in (1,2):
            payload=bytes(range(256))*(73729 if n==1 else 41)
            input_name=f"folder/input{n}.bin"
            output_name=f"folder/output{n}.bin"
            call("PUT",base+"/file"+path_query(input_name),payload,201)
            expect(call("GET",base+"/file"+path_query(input_name),raw=True)==payload,"host upload/download differs")
            call("PUT",base,{"attached":True})
            wait(lambda:status_is(True,True),"guest mount did not complete",75)
            wait(lambda:f"REMU_FILE_COPIED_{n}" in serial(),"guest could not read/write exchange file",75)
            listing=call("GET",base+"/files"+path_query("folder"))
            item=next(item for item in listing if item["name"]==f"output{n}.bin")
            expect(item["size_bytes"]==len(payload) and item["mode"]=="0640",f"bad file metadata {item}")
            expect(call("GET",base+"/file"+path_query(output_name),raw=True)==payload,"guest file download differs")
            call("PUT",base,{"attached":False})
            wait(lambda:status_is(False,False),"guest unmount did not complete",75)
            expect(rig.call("/"+vm)["state"]=="running","VM stopped during detach")
            print(f"PASS attach, upload, guest read/write, metadata, download and detach cycle {n}",flush=True)
        expect(serial().count("REMU_FILE_BOOT")==1,"VM rebooted during transfer")
        print("PASS transfer reattached on the same running VM",flush=True)
        call("POST",f"vms/{vm}/stop",{},202)
        rig.state_is(vm,"stopped")
        transfer_dir=rig.state/"file-transfers"/vm
        expect((transfer_dir/"files"/"folder"/"output1.bin").is_file(),"stop deleted transferred data")
        call("POST",f"vms/{vm}/start",{},202)
        rig.state_is(vm,"running",120)
        expect(call("GET",base+"/file"+path_query("folder/output1.bin"),raw=True)==bytes(range(256))*73729,"cold start did not preserve file")
        call("POST",f"vms/{vm}/stop",{},202)
        rig.state_is(vm,"stopped")
        print("PASS stop and cold restart preserve the VM transfer folder",flush=True)
        if args.restart_daemon_before_delete:
            command=rig.process.args
            rig.stop_server()
            rig.process=subprocess.Popen(command,cwd=rig.directory)

            def node_ready():
                try:
                    return any(node["state"]=="ready" for node in rig.call(resource="/v1/nodes"))
                except OSError:
                    if rig.process.poll() is not None:
                        raise RuntimeError("remud exited during restart")
                    return False

            wait(node_ready,"daemon failed to restart",20)
            rig.state_is(vm,"stopped")
        call("DELETE",f"vms/{vm}",status=202)

        def deleted():
            current=call("GET","container-jobs/"+job["id"])
            if current["state"]=="delete_failed": raise AssertionError(current)
            return current["state"]=="deleted"

        wait(deleted,"container VM deletion timed out",120)
        expect(not transfer_dir.exists(),"permanent deletion left the host transfer folder")
        call("GET",f"vms/{vm}",status=404)
        print("PASS permanent VM deletion removed the populated host folder",flush=True)
    except Exception:
        if vm and rig.process and rig.process.poll() is None:
            print("Guest primary serial tail:",rig.console(vm)[-5000:],flush=True)
            print("Guest workload serial tail:",serial()[-2500:],flush=True)
        raise
    finally:
        if web_process and web_process.poll() is None:
            web_process.terminate()
            web_process.wait(10)
        rig.stop_server()


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin",type=Path,required=True)
    parser.add_argument("--container-base",type=Path,required=True)
    parser.add_argument("--image",required=True)
    parser.add_argument("--group",action="store_true")
    parser.add_argument("--admin",type=Path,help="exercise concurrent transfers through two authenticated web sessions")
    parser.add_argument("--restart-daemon-before-delete",action="store_true")
    args=parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="remu-transfer-test-") as directory:
        test(args,directory)
