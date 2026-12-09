using System.Net;
using System.Text;
using Blankonlabs.V1;
using BlankOnLabs.Core.Connection;
using Grpc.Core;

namespace BlankOnLabs.Core.Tests;

public class TlsCheckTests
{
    private static readonly TestPki Pki = new();

    [Fact]
    public void AcceptsTheLabsMaster() => Assert.Null(MasterTls.CheckServerCertificate(Pki.Server, Pki.Ca));

    [Fact]
    public void RejectsAnotherLab()
    {
        var other = new TestPki();
        var why = MasterTls.CheckServerCertificate(other.Server, Pki.Ca);
        Assert.NotNull(why);
        Assert.True(why.Contains("isn’t from your lab"), why);
    }

    [Fact]
    public void RequiresTheNameBlankonlabsMaster()
    {
        var (cert, _, _) = Pki.Issue("some host", ["t14gen2.local"], TestPki.ServerAuth);
        Assert.Contains("blankonlabs-master", MasterTls.CheckServerCertificate(cert, Pki.Ca));
        var (noSan, _, _) = Pki.Issue("blankonlabs-master", [], TestPki.ServerAuth);
        Assert.NotNull(MasterTls.CheckServerCertificate(noSan, Pki.Ca)); // the CN doesn't count
    }

    [Fact]
    public void ANodeOrTeacherCertificateCantPoseAsTheMaster()
    {
        var (node, _, _) = Pki.Issue("pc-01", ["blankonlabs-master"], TestPki.ClientAuth);
        Assert.Contains("server certificate", MasterTls.CheckServerCertificate(node, Pki.Ca));
    }

    [Fact]
    public void FindsDnsNames()
    {
        Assert.True(MasterTls.HasDnsName(Pki.Server, "BLANKONLABS-MASTER"));
        Assert.False(MasterTls.HasDnsName(Pki.Client, "blankonlabs-master"));
    }
}

public sealed class MasterClientTests : IAsyncLifetime
{
    private readonly TestPki _pki = new();
    private FakeMaster _master = null!;

    public async Task InitializeAsync() => _master = await FakeMaster.StartAsync(_pki.Server, _pki.Ca);

    public async Task DisposeAsync() => await _master.DisposeAsync();

    private ConnectionFile File(params string[] addresses) => _pki.Connection(addresses);

    [Fact]
    public async Task ConnectsWithTheTeachersCertificate()
    {
        using var c = MasterClient.Create(File(), HostPort.Parse(_master.Address, 0));
        var who = await c.WhoAmIAsync();
        Assert.Equal("teacher budi", who.Who);
        Assert.Equal("CN=teacher budi", _master.Service.LastClientSubject);
    }

    [Fact]
    public async Task LoadsEverythingAndCopesWithAnOldMaster()
    {
        _master.Service.Nodes.Add(new NodeInfo { Id = "1", Name = "pc-01", Room = "Lab 1", Online = true });
        _master.Service.Vms.Add(new VmInfo { Name = "image-1", State = VmState.Off, MemoryMb = 4096, Cpus = 2 });
        using var c = MasterClient.Create(File(), HostPort.Parse(_master.Address, 0));
        var d = await c.LoadAsync();
        Assert.Equal("pc-01", Assert.Single(d.Nodes).Name);
        Assert.Null(d.Pin);
        Assert.Equal("image-1", Assert.Single(d.Vms).Name);
        Assert.Empty(d.Deploys); // ListDeploys is unimplemented there

        var e = await Assert.ThrowsAsync<MasterException>(() => c.DeploysAsync());
        Assert.Equal(StatusCode.Unimplemented, e.Code);
        Assert.Contains("older than this program", e.Message);
    }

    [Fact]
    public async Task ConnectorFallsBackFromDeadAddresses()
    {
        var dead = $"127.0.0.1:{FreePort()}";
        var connector = new Connector((_, _, _) => Task.FromResult<IReadOnlyList<FoundMaster>>([]));
        using var c = await connector.ConnectAsync(File(dead, _master.Address), lastAddress: null);
        Assert.Equal(_master.Address, c.Address);
        Assert.Equal("teacher budi", connector.Who?.Who);
    }

    [Fact]
    public async Task ConnectorTriesTheLastWorkingAddressFirst()
    {
        var connector = new Connector();
        var file = File($"127.0.0.1:{FreePort()}");
        Assert.Equal(_master.Address, connector.ConnectAsync(file, _master.Address).Result.Address);
        Assert.Equal([_master.Address, file.Addresses[0]], Connector.Candidates(file, _master.Address).Select(a => a.ToString()));
    }

    [Fact]
    public async Task ConnectorUsesDiscoveryWhenNoAddressAnswers()
    {
        var found = new FoundMaster(IPAddress.Loopback, new DiscoveryAnswer(7443, 7444, false, _pki.Connection().CaFingerprint, "t14gen2", _master.Port));
        var connector = new Connector((_, _, _) => Task.FromResult<IReadOnlyList<FoundMaster>>([found]));
        using var c = await connector.ConnectAsync(File($"127.0.0.1:{FreePort()}"), null);
        Assert.Equal(_master.Address, c.Address);
    }

    [Fact]
    public async Task ConnectorExplainsEverythingThatFailed()
    {
        var port = FreePort();
        var connector = new Connector((_, _, _) => Task.FromResult<IReadOnlyList<FoundMaster>>([]));
        var e = await Assert.ThrowsAsync<MasterException>(() => connector.ConnectAsync(File($"127.0.0.1:{port}"), null));
        Assert.Contains("Can’t reach t14gen2.", e.Message);
        Assert.Contains($"127.0.0.1:{port}: nothing is listening there", e.Message);
        Assert.Contains("No master of your lab answered", e.Message);
    }

    [Fact]
    public async Task AMasterOfAnotherLabIsRefused()
    {
        var other = new TestPki();
        await using var impostor = await FakeMaster.StartAsync(other.Server, _pki.Ca);
        using var c = MasterClient.Create(File(), HostPort.Parse(impostor.Address, 0));
        var e = await Assert.ThrowsAsync<MasterException>(() => c.WhoAmIAsync());
        Assert.Contains("isn’t from your lab", e.Message);
        Assert.Empty(impostor.Service.Calls);
    }

    [Fact]
    public async Task AMasterThatDoesntKnowTheTeacherRefusesTheConnection()
    {
        var stranger = new TestPki();
        // Our CA's master, but the teacher's certificate is from another lab.
        var file = File() with { CertPem = stranger.ClientPem, KeyPem = stranger.ClientKeyPem };
        using var c = MasterClient.Create(file, HostPort.Parse(_master.Address, 0));
        var e = await Assert.ThrowsAsync<MasterException>(() => c.WhoAmIAsync());
        Assert.True(e.IsConnectionProblem, e.Message);
        Assert.Empty(_master.Service.Calls);
    }

    [Fact]
    public async Task ARefusalStopsTheConnector()
    {
        _master.Service.Refusal = StatusCode.PermissionDenied;
        var discovered = false;
        var connector = new Connector((_, _, _) => { discovered = true; return Task.FromResult<IReadOnlyList<FoundMaster>>([]); });
        var e = await Assert.ThrowsAsync<MasterException>(() => connector.ConnectAsync(File(_master.Address, $"127.0.0.1:{FreePort()}"), null));
        Assert.Equal(StatusCode.PermissionDenied, e.Code);
        Assert.Contains("no longer accepts this connection file", e.Message);
        Assert.False(discovered);
        Assert.Single(_master.Service.Calls); // nothing else was tried
    }

    [Fact]
    public async Task WatchYieldsKindsUntilTheMasterCloses()
    {
        using var c = MasterClient.Create(File(), HostPort.Parse(_master.Address, 0));
        var kinds = new List<Event.Types.Kind>();
        await foreach (var k in c.WatchAsync())
        {
            kinds.Add(k);
        }
        Assert.Equal([Event.Types.Kind.Nodes, Event.Types.Kind.Vms], kinds);
    }

    [Fact]
    public async Task VmDisplayIsAByteStream()
    {
        _master.Service.Vms.Add(new VmInfo { Name = "image-1", State = VmState.Running });
        using var c = MasterClient.Create(File(), HostPort.Parse(_master.Address, 0));
        await using var s = await c.VmDisplayAsync("image-1");
        var buf = new byte[64];
        var hello = Encoding.UTF8.GetBytes("hello image-1");
        Assert.Equal(hello, await ReadExactly(s, hello.Length));
        await s.WriteAsync(Encoding.UTF8.GetBytes("RFB 003.008\n"));
        await s.WriteAsync(new byte[] { 1, 2, 3 });
        Assert.Equal(Encoding.UTF8.GetBytes("RFB 003.008\n").Concat(new byte[] { 1, 2, 3 }).ToArray(), await ReadExactly(s, 15));

        var e = await Assert.ThrowsAsync<MasterException>(() => c.VmDisplayAsync("nope"));
        Assert.Equal("nope isn’t running", e.Message);
    }

    [Fact]
    public async Task DeployFindsAnOldMasterBeforeTouchingTheVm()
    {
        _master.Service.Vms.Add(new VmInfo { Name = "image-1", State = VmState.Running });
        using var c = MasterClient.Create(File(), HostPort.Parse(_master.Address, 0));
        var req = new DeployRequest { Vm = "image-1", RebootNow = true };
        req.Rooms.Add("Lab 1");
        // DeploysAsync fails on this fake (unimplemented): an old master is found out before anything happens.
        var old = await Assert.ThrowsAsync<MasterException>(() => DeployFlow.PrepareAndDeployAsync(c, req, null));
        Assert.Equal("The master needs updating", Texts.ExplainDeployFailure("image-1", old.Message).Title);
        Assert.DoesNotContain(_master.Service.Calls, x => x.StartsWith("VmAction", StringComparison.Ordinal));
    }

    [Fact]
    public async Task DeployFlowEndToEnd()
    {
        _master.Service.CanDeploy = true;
        _master.Service.PollsUntilOff = 2;
        _master.Service.Vms.Add(new VmInfo { Name = "image-1", State = VmState.Running });
        using var c = MasterClient.Create(File(), HostPort.Parse(_master.Address, 0));
        var status = new List<string>();
        var req = new DeployRequest { Vm = "image-1", RebootNow = true, TestFirst = true };
        req.Rooms.Add("Lab 1");
        var d = await DeployFlow.PrepareAndDeployAsync(c, req, new SyncProgress(status.Add), poll: TimeSpan.FromMilliseconds(20));
        Assert.Equal(7, d.Id);
        Assert.Equal(["Shutting down image-1…", "Checking image-1’s disk…", "Starting to save image-1…"], status);
        var calls = _master.Service.Calls;
        Assert.Contains("VmAction image-1 Shutdown", calls);
        Assert.True(calls.IndexOf("CheckDeploy image-1") > calls.IndexOf("VmAction image-1 Shutdown"));
        Assert.Equal("Deploy image-1 Lab 1 now=True test=True", calls[^1]);

        // A disk that can't be deployed: the master's reason, in full.
        _master.Service.Check = new DeployCheck { Ok = false, Problem = "No btrfs system found on the VM’s disk." };
        var e = await Assert.ThrowsAsync<MasterException>(() => DeployFlow.PrepareAndDeployAsync(c, req, null));
        Assert.Equal(("This VM can’t be deployed as it is", "No btrfs system found on the VM’s disk."), Texts.ExplainDeployFailure("image-1", e.Message));
    }

    [Fact]
    public async Task DeployFlowGivesUpOnAVmThatWontShutDown()
    {
        _master.Service.CanDeploy = true;
        _master.Service.PollsUntilOff = 1000;
        _master.Service.Vms.Add(new VmInfo { Name = "image-1", State = VmState.Running });
        using var c = MasterClient.Create(File(), HostPort.Parse(_master.Address, 0));
        var req = new DeployRequest { Vm = "image-1" };
        var e = await Assert.ThrowsAsync<MasterException>(() => DeployFlow.PrepareAndDeployAsync(c, req, null, poll: TimeSpan.FromMilliseconds(5), maxPolls: 3));
        Assert.Contains("didn’t shut down by itself", e.Message);
        Assert.Equal("image-1 is still running", Texts.ExplainDeployFailure("image-1", e.Message).Title);
    }

    private sealed class SyncProgress(Action<string> a) : IProgress<string>
    {
        public void Report(string value) => a(value);
    }

    private static async Task<byte[]> ReadExactly(Stream s, int n)
    {
        var b = new byte[n];
        await s.ReadExactlyAsync(b).AsTask().WaitAsync(TimeSpan.FromSeconds(10));
        return b;
    }

    private static int FreePort()
    {
        using var l = new System.Net.Sockets.TcpListener(IPAddress.Loopback, 0);
        l.Start();
        return ((IPEndPoint)l.LocalEndpoint).Port;
    }
}
