using System.Net;
using System.Security.Cryptography.X509Certificates;
using Blankonlabs.V1;
using BlankOnLabs.Core.Connection;
using Grpc.Core;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;
using Microsoft.AspNetCore.Server.Kestrel.Core;
using Microsoft.AspNetCore.Server.Kestrel.Https;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;

namespace BlankOnLabs.Core.Tests;

/// <summary>
/// The Admin service as a test double, answering over TLS on loopback
/// with client certificates required, like the real master.
/// </summary>
public sealed class FakeAdminService : Admin.AdminBase
{
    public List<NodeInfo> Nodes { get; } = [];
    public List<VmInfo> Vms { get; } = [];
    public List<string> Calls { get; } = [];
    public string? LastClientSubject { get; private set; }
    /// <summary>After a Shutdown, the VM reports Off after this many ListVms calls.</summary>
    public int PollsUntilOff { get; set; } = 2;
    public DeployCheck Check { get; set; } = new() { Ok = true, Subvolume = "@rootfs", Os = "Debian GNU/Linux 13" };
    /// <summary>WhoAmI and GetPin fail with this (e.g. a removed teacher).</summary>
    public StatusCode? Refusal { get; set; }
    /// <summary>Off: ListDeploys is unimplemented, like an old master.</summary>
    public bool CanDeploy { get; set; }

    private void Refuse()
    {
        if (Refusal is { } code)
        {
            throw new RpcException(new Status(code, code == StatusCode.PermissionDenied ? "the master no longer accepts this connection file for budi; ask the lab admin for a new one" : ""));
        }
    }

    public override Task<DeployList> ListDeploys(Empty request, ServerCallContext context)
    {
        Note(context, "ListDeploys");
        if (!CanDeploy)
        {
            throw new RpcException(new Status(StatusCode.Unimplemented, ""));
        }
        return Task.FromResult(new DeployList());
    }

    private int _pollsLeft = -1;

    private void Note(ServerCallContext ctx, string call)
    {
        lock (Calls)
        {
            Calls.Add(call);
        }
        LastClientSubject = ctx.GetHttpContext().Connection.ClientCertificate?.Subject;
    }

    public override Task<WhoAmIReply> WhoAmI(Empty request, ServerCallContext context)
    {
        Note(context, "WhoAmI");
        Refuse();
        return Task.FromResult(new WhoAmIReply { Who = "teacher budi", MasterName = "fake" });
    }

    public override Task<NodeList> ListNodes(Empty request, ServerCallContext context)
    {
        Note(context, "ListNodes");
        var l = new NodeList();
        l.Nodes.AddRange(Nodes);
        return Task.FromResult(l);
    }

    public override Task<PinInfo> GetPin(Empty request, ServerCallContext context)
    {
        Note(context, "GetPin");
        Refuse();
        return Task.FromResult(new PinInfo());
    }

    public override Task<JobList> ListJobs(Empty request, ServerCallContext context)
    {
        Note(context, "ListJobs");
        return Task.FromResult(new JobList());
    }

    public override Task<VmList> ListVms(Empty request, ServerCallContext context)
    {
        Note(context, "ListVms");
        lock (Vms)
        {
            if (_pollsLeft > 0 && --_pollsLeft == 0)
            {
                foreach (var v in Vms)
                {
                    v.State = VmState.Off;
                }
            }
            var l = new VmList();
            l.Vms.AddRange(Vms.Select(v => v.Clone()));
            return Task.FromResult(l);
        }
    }

    public override Task<Empty> VmAction(VmActionRequest request, ServerCallContext context)
    {
        Note(context, $"VmAction {request.Name} {request.Action}");
        if (request.Action == VmActionRequest.Types.Action.Shutdown)
        {
            lock (Vms)
            {
                _pollsLeft = PollsUntilOff;
            }
        }
        return Task.FromResult(new Empty());
    }

    public override Task<DeployCheck> CheckDeploy(VmName request, ServerCallContext context)
    {
        Note(context, $"CheckDeploy {request.Name}");
        return Task.FromResult(Check);
    }

    public override Task<DeployInfo> Deploy(DeployRequest request, ServerCallContext context)
    {
        Note(context, $"Deploy {request.Vm} {string.Join(",", request.Rooms)} now={request.RebootNow} test={request.TestFirst}");
        var d = new DeployInfo { Id = 7, Vm = request.Vm, Version = 3, State = DeployState.Saving, RebootNow = request.RebootNow };
        d.Rooms.AddRange(request.Rooms);
        return Task.FromResult(d);
    }

    public override async Task Watch(Empty request, IServerStreamWriter<Event> responseStream, ServerCallContext context)
    {
        Note(context, "Watch");
        await responseStream.WriteAsync(new Event { Kind = Event.Types.Kind.Nodes });
        await responseStream.WriteAsync(new Event { Kind = Event.Types.Kind.Vms });
        // Then the master "goes away": the stream ends.
    }

    /// <summary>Echoes every byte back, after the first message (which names the VM).</summary>
    public override async Task VmDisplay(IAsyncStreamReader<DisplayData> requestStream, IServerStreamWriter<DisplayData> responseStream, ServerCallContext context)
    {
        Note(context, "VmDisplay");
        if (!await requestStream.MoveNext())
        {
            return;
        }
        var vm = requestStream.Current.Vm;
        if (!Vms.Any(v => v.Name == vm && v.State == VmState.Running))
        {
            throw new RpcException(new Status(StatusCode.FailedPrecondition, $"{vm} isn’t running"));
        }
        await responseStream.WriteAsync(new DisplayData { Data = Google.Protobuf.ByteString.CopyFromUtf8("hello " + vm) });
        while (await requestStream.MoveNext())
        {
            await responseStream.WriteAsync(new DisplayData { Data = requestStream.Current.Data });
        }
    }
}

public sealed class FakeMaster : IAsyncDisposable
{
    private readonly WebApplication _app;

    private FakeMaster(WebApplication app, FakeAdminService service, int port)
    {
        _app = app;
        Service = service;
        Port = port;
    }

    public FakeAdminService Service { get; }
    public int Port { get; }
    public string Address => $"127.0.0.1:{Port}";

    /// <summary>Starts a master whose server certificate is <paramref name="serverCert"/> and that trusts client certificates from <paramref name="clientCa"/>.</summary>
    public static async Task<FakeMaster> StartAsync(X509Certificate2 serverCert, X509Certificate2 clientCa)
    {
        var service = new FakeAdminService();
        var builder = WebApplication.CreateSlimBuilder();
        builder.Logging.ClearProviders();
        builder.Services.AddGrpc();
        builder.Services.AddSingleton(service);
        // Kestrel on Linux wants the key in a form SslStream can use.
        var pfx = X509CertificateLoader.LoadPkcs12(serverCert.Export(X509ContentType.Pkcs12), null);
        builder.WebHost.ConfigureKestrel(k => k.Listen(IPAddress.Loopback, 0, lo =>
        {
            lo.Protocols = HttpProtocols.Http2;
            lo.UseHttps(pfx, https =>
            {
                https.ClientCertificateMode = ClientCertificateMode.RequireCertificate;
                https.ClientCertificateValidation = (cert, _, _) =>
                {
                    using var chain = new X509Chain();
                    chain.ChainPolicy.TrustMode = X509ChainTrustMode.CustomRootTrust;
                    chain.ChainPolicy.CustomTrustStore.Add(clientCa);
                    chain.ChainPolicy.RevocationMode = X509RevocationMode.NoCheck;
                    return chain.Build(cert);
                };
            });
        }));
        var app = builder.Build();
        app.MapGrpcService<FakeAdminService>();
        await app.StartAsync();
        var address = app.Services.GetRequiredService<IServer>().Features.Get<IServerAddressesFeature>()!.Addresses.First();
        return new FakeMaster(app, service, new Uri(address).Port);
    }

    public async ValueTask DisposeAsync()
    {
        await _app.StopAsync();
        await _app.DisposeAsync();
    }
}
