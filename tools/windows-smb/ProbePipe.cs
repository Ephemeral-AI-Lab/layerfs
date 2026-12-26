// The test server has no network adapter. Connect only the local SMB client
// to its private loopback port. Do not inspect or terminate SMB sessions.
using System;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Threading;
using System.Threading.Tasks;
public sealed class ProbePipe : IDisposable {
    private readonly TcpListener listener = new TcpListener(IPAddress.Loopback,0);
    private readonly string distro, user, container;
    private readonly ConcurrentBag<Task> pumps = new ConcurrentBag<Task>();
    private readonly CancellationTokenSource stop = new CancellationTokenSource();
    private readonly Task accepting;
    public int Port => ((IPEndPoint)listener.LocalEndpoint).Port;
    public ProbePipe(string distro, string user, string container) {
        this.distro=distro;
        this.user=user;
        this.container=container;
        listener.Start();
        accepting=Accept();
    }
    private async Task Accept() {
        try {
            while(!stop.IsCancellationRequested) {
                var client=await listener.AcceptTcpClientAsync(stop.Token);
                pumps.Add(Pump(client));
            }
        } catch (Exception) when (stop.IsCancellationRequested) { }
    }
    private async Task Pump(TcpClient client) {
        using(client) {
            var info=new ProcessStartInfo("wsl.exe") {
                UseShellExecute=false, CreateNoWindow=true,
                RedirectStandardInput=true, RedirectStandardOutput=true
            };
            foreach (var arg in new[] {"-d",distro,"-u",user,"--exec","docker","exec","-i",
                container,"socat","STDIO","TCP4:127.0.0.1:1445"}) info.ArgumentList.Add(arg);
            using var child=Process.Start(info);
            try {
                using var stream=client.GetStream();
                var a=stream.CopyToAsync(child.StandardInput.BaseStream,stop.Token);
                var b=child.StandardOutput.BaseStream.CopyToAsync(stream,stop.Token);
                await await Task.WhenAny(a,b);
            } catch(System.IO.IOException e) when(e.InnerException is SocketException s &&
                    s.SocketErrorCode==SocketError.ConnectionReset) {
                // Windows can reset a superseded connection. The mapping
                // call reports the actual negotiation or session failure.
                Console.Error.WriteLine("SMB client reset the loopback stream");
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
        if(!accepting.Wait(2000) || !Task.WaitAll(pumps.ToArray(),4000))
            throw new TimeoutException("SMB pipe shutdown");
        stop.Dispose();
    }
}
