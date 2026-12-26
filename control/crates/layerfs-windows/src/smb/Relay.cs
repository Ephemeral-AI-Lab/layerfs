using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Net;
using System.Net.Sockets;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Threading.Tasks;

// A separate local pipe for each explicitly invited Windows principal.
// Never trust a user name or SID supplied by a client.
public sealed class LocalGrant : IDisposable {
    readonly NamedPipeServerStream pipe;
    readonly Task serving;
    readonly CancellationTokenSource stop = new();
    public LocalGrant(string id, string sid, string packet) {
        var user = new SecurityIdentifier(sid);
        var owner = WindowsIdentity.GetCurrent().User;
        if (owner == user || !user.IsAccountSid()) throw new ArgumentException("Expected another Windows account");
        user.Translate(typeof(NTAccount));
        var acl = new PipeSecurity();
        acl.SetOwner(owner);
        acl.SetAccessRuleProtection(true,false);
        acl.AddAccessRule(new PipeAccessRule(new SecurityIdentifier(WellKnownSidType.NetworkSid,null),
            PipeAccessRights.FullControl,AccessControlType.Deny));
        acl.AddAccessRule(new PipeAccessRule(owner,PipeAccessRights.FullControl,AccessControlType.Allow));
        acl.AddAccessRule(new PipeAccessRule(user,PipeAccessRights.Read | PipeAccessRights.WriteData,AccessControlType.Allow));
        pipe = NamedPipeServerStreamAcl.Create(id+"-"+sid, PipeDirection.InOut, 1,
            PipeTransmissionMode.Byte, PipeOptions.Asynchronous | PipeOptions.FirstPipeInstance, 32, 256, acl);
        serving=Serve(user,Encoding.ASCII.GetBytes(packet+"\n"));
    }
    async Task Serve(SecurityIdentifier user, byte[] packet) {
        while (!stop.IsCancellationRequested) {
            try {
                await pipe.WaitForConnectionAsync(stop.Token);
                using var window=CancellationTokenSource.CreateLinkedTokenSource(stop.Token);
                window.CancelAfter(3000);
                var b=new byte[1];
                if (await pipe.ReadAsync(b,window.Token)!=1 || b[0]!=1) continue;
                bool allowed=false;
                pipe.RunAsClient(()=>{
                    using var client=WindowsIdentity.GetCurrent(true);
                    allowed=client!=null && client.User==user;
                });
                if (allowed) {
                    await pipe.WriteAsync(packet,window.Token);
                    // Let the client acknowledge receipt before disconnect.
                    await pipe.ReadAsync(b,window.Token);
                }
            } catch (OperationCanceledException) { }
              catch (IOException) when (!stop.IsCancellationRequested) { }
              finally { if (pipe.IsConnected) pipe.Disconnect(); }
        }
    }
    public void Dispose() {
        stop.Cancel();
        try {
            if (!serving.Wait(4000)) throw new TimeoutException("Grant shutdown");
        } finally { pipe.Dispose(); stop.Dispose(); }
    }
}

// One loopback transport per mount. SMB authentication and encryption
// terminate at Samba in a container with no external network interface.
public sealed class LocalRelay : IDisposable {
    readonly TcpListener listener=new(IPAddress.Loopback,0);
    readonly string[] command;
    readonly CancellationTokenSource stop=new();
    readonly Task accepting;
    readonly HashSet<Task> active=new();
    public static string ReadCommand(Task serverExit) {
        var input=Task.Run(Console.ReadLine);
        if(Task.WaitAny(input,serverExit)==1) throw new IOException("SMB server exited");
        return input.GetAwaiter().GetResult();
    }
    public int Port => ((IPEndPoint)listener.LocalEndpoint).Port;
    public LocalRelay(string distro,string user,string token) {
        command=new[]{"-d",distro,"-u",user,"--exec","docker","exec","-i",token,
            "socat","STDIO","TCP4:127.0.0.1:1445"};
        listener.Start();
        accepting=Accept();
    }
    async Task Accept() {
        try {
            while(!stop.IsCancellationRequested) {
                var client=await listener.AcceptTcpClientAsync(stop.Token);
                var task=Pump(client);
                lock(active) active.Add(task);
                _=task.ContinueWith(t=>{
                    if(t.IsFaulted) Console.Error.WriteLine("SMB transport disconnected: "+t.Exception.GetBaseException().Message);
                    lock(active) active.Remove(t);
                },TaskScheduler.Default);
            }
        } catch(Exception) when(stop.IsCancellationRequested) { }
    }
    async Task Pump(TcpClient client) {
        using(client) {
            var info=new ProcessStartInfo(Path.Combine(Environment.SystemDirectory,"wsl.exe")) {
                UseShellExecute=false, CreateNoWindow=true,
                RedirectStandardInput=true, RedirectStandardOutput=true
            };
            foreach(var arg in command) info.ArgumentList.Add(arg);
            using var child=Process.Start(info);
            try {
                using var stream=client.GetStream();
                var a=stream.CopyToAsync(child.StandardInput.BaseStream,stop.Token);
                var b=child.StandardOutput.BaseStream.CopyToAsync(stream,stop.Token);
                await await Task.WhenAny(a,b);
            } catch(Exception) when(stop.IsCancellationRequested) { }
            finally {
                child.StandardInput.Close();
                if(!child.WaitForExit(1500)) child.Kill(true);
            }
        }
    }
    public void Dispose() {
        stop.Cancel();
        listener.Stop();
        if(!accepting.Wait(2000)) throw new TimeoutException("SMB listener shutdown");
        Task[] pending;
        lock(active) pending=new List<Task>(active).ToArray();
        if(!Task.WaitAll(pending,4000)) throw new TimeoutException("SMB streams did not close");
        stop.Dispose();
    }
}
