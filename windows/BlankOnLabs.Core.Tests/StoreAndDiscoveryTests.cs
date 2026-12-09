using System.Net;
using System.Net.Sockets;
using System.Text;
using BlankOnLabs.Core.Connection;

namespace BlankOnLabs.Core.Tests;

public sealed class ConnectionStoreTests : IDisposable
{
    private static readonly TestPki Pki = new();
    private readonly string _dir = Path.Combine(Path.GetTempPath(), "blankonlabs-tests-" + Guid.NewGuid().ToString("N"));

    public void Dispose()
    {
        if (Directory.Exists(_dir))
        {
            Directory.Delete(_dir, true);
        }
    }

    /// <summary>Stands in for DPAPI: reversible, but the key isn't readable on disk.</summary>
    private sealed class XorProtector : IKeyProtector
    {
        public string Name => "test-xor";
        public byte[] Protect(byte[] data) => data.Select(b => (byte)(b ^ 0x5a)).ToArray();
        public byte[] Unprotect(byte[] data) => Protect(data);
    }

    [Fact]
    public void AddListRememberRemove()
    {
        var store = new FileConnectionStore(_dir, new XorProtector());
        Assert.Empty(store.List());
        Assert.Null(store.Current());

        var c = store.Add(Pki.Connection());
        Assert.Equal("budi@t14gen2", c.Id);
        Assert.Equal("budi@t14gen2", store.CurrentId);

        // The private key isn't stored in the clear.
        var onDisk = File.ReadAllText(Directory.GetFiles(_dir, "*.connection.json").Single());
        Assert.DoesNotContain("PRIVATE KEY", onDisk);
        Assert.Contains("BEGIN CERTIFICATE", onDisk);

        store.RememberAddress(c.Id, "10.0.0.9:7445");
        var again = new FileConnectionStore(_dir, new XorProtector()).Current();
        Assert.NotNull(again);
        Assert.Equal("10.0.0.9:7445", again.LastAddress);
        Assert.Equal(Pki.ClientKeyPem.Trim(), again.File.KeyPem);

        // Importing the same teacher/master again replaces it.
        store.Add(Pki.Connection(["1.2.3.4"]));
        var list = store.List();
        Assert.Single(list);
        Assert.Equal(["1.2.3.4:7445"], list[0].File.Addresses);
        Assert.Null(list[0].LastAddress);

        store.Remove(c.Id);
        Assert.Empty(store.List());
        Assert.Null(store.CurrentId);
    }

    [Fact]
    public void SeveralConnectionsAndAKeyFromElsewhere()
    {
        var store = new FileConnectionStore(_dir, new XorProtector());
        var other = new TestPki();
        var a = store.Add(Pki.Connection());
        var b = store.Add(ConnectionFile.Parse(other.ConnectionJson()) with { MasterName = "lab-server" });
        Assert.Equal(2, store.List().Count);
        Assert.Equal(b.Id, store.Current()!.Id);
        store.CurrentId = a.Id;
        Assert.Equal(a.Id, store.Current()!.Id);

        // A store with another protector (e.g. DPAPI vs. none) leaves them out and says why.
        var plain = new FileConnectionStore(_dir, new PlainKeyProtector());
        Assert.Empty(plain.List());
        Assert.Equal(2, plain.Problems.Count);
        Assert.Contains("test-xor", plain.Problems[0]);
    }

    [Fact]
    public void IdsAreSafeFileNames() =>
        Assert.Equal("bu_di@lab_1_..", FileConnectionStore.IdFor(Pki.Connection() with { Teacher = "bu di", MasterName = "lab/1\\.." }));
}

public class DiscoveryTests
{
    private static readonly TestPki Pki = new();

    [Fact]
    public void ParsesAnswers()
    {
        var a = Discovery.Parse("BLANKONLABS! 1 port=7443 pair=7444 pin=0 ca=ab12 admin=17445 name=t14gen2"u8);
        Assert.Equal(new DiscoveryAnswer(7443, 7444, false, "ab12", "t14gen2", 17445), a);

        // Old masters don't say admin=; unknown keys are fine.
        var old = Discovery.Parse("BLANKONLABS! 1 port=7443 pair=7444 pin=1 ca=ff name=x future=yes"u8);
        Assert.NotNull(old);
        Assert.Equal(7445, old.AdminPort);
        Assert.True(old.Pairing);
    }

    [Theory]
    [InlineData("hello")]
    [InlineData("BLANKONLABS? 1")]
    [InlineData("BLANKONLABS! 1 port=7443")]
    [InlineData("BLANKONLABS! 1 port=7443 pair=7444 garbage")]
    [InlineData("BLANKONLABS! 1 port=x pair=7444")]
    [InlineData("BLANKONLABS! 1 port=7443 pair=7444 admin=99999")]
    public void RejectsNonAnswers(string text) => Assert.Null(Discovery.Parse(Encoding.UTF8.GetBytes(text)));

    [Fact]
    public void RejectsInvalidUtf8() => Assert.Null(Discovery.Parse([0x42, 0xff, 0xfe]));

    [Fact]
    public void FingerprintIsSha256OfTrimmedPem()
    {
        // sha256("abc"), as blankonlabs_proto::pairing::ca_fingerprint computes over the trimmed text.
        Assert.Equal("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", Discovery.CaFingerprint("  abc\n"));
        Assert.Equal(Discovery.CaFingerprint(Pki.CaPem), Discovery.CaFingerprint(Pki.CaPem.Trim() + "\r\n"));
        var mine = new DiscoveryAnswer(1, 2, false, Discovery.CaFingerprint(Pki.CaPem), "m", 7445);
        Assert.True(Discovery.IsOurLab(mine, Pki.CaPem));
        Assert.False(Discovery.IsOurLab(mine with { Ca = mine.Ca.ToUpperInvariant() }, Pki.CaPem));
        Assert.False(Discovery.IsOurLab(mine, new TestPki().CaPem));
    }

    [Fact]
    public void BroadcastAddresses()
    {
        Assert.Equal(IPAddress.Parse("192.168.18.255"), Discovery.Broadcast(IPAddress.Parse("192.168.18.240"), IPAddress.Parse("255.255.255.0")));
        Assert.Equal(IPAddress.Parse("10.255.255.255"), Discovery.Broadcast(IPAddress.Parse("10.1.2.3"), IPAddress.Parse("255.0.0.0")));
        Assert.Contains(IPAddress.Broadcast, Discovery.BroadcastAddresses());
    }

    [Fact]
    public async Task FindsOnlyOurLabsMaster()
    {
        // Two fake masters on loopback: another lab's and ours.
        using var foreign = new UdpClient(new IPEndPoint(IPAddress.Loopback, 0));
        using var ours = new UdpClient(new IPEndPoint(IPAddress.Loopback, 0));
        var fp = Discovery.CaFingerprint(Pki.CaPem);
        async Task Answer(UdpClient u, string text)
        {
            var q = await u.ReceiveAsync();
            Assert.Equal(Discovery.QuestionText, Encoding.UTF8.GetString(q.Buffer));
            await u.SendAsync(Encoding.UTF8.GetBytes(text), q.RemoteEndPoint);
        }
        var t1 = Answer(foreign, $"BLANKONLABS! 1 port=7443 pair=7444 pin=0 ca={new string('0', 64)} admin=7445 name=other");
        var t2 = Answer(ours, $"BLANKONLABS! 1 port=7443 pair=7444 pin=0 ca={fp} admin=17445 name=t14gen2");
        var seen = new List<bool>();
        var found = await Discovery.FindAsync(Pki.CaPem, TimeSpan.FromSeconds(1.5), default,
            [(IPEndPoint)foreign.Client.LocalEndPoint!, (IPEndPoint)ours.Client.LocalEndPoint!],
            onAnswer: (_, _, mine) => { lock (seen) seen.Add(mine); });
        await Task.WhenAll(t1, t2);
        var m = Assert.Single(found);
        Assert.Equal(IPAddress.Loopback, m.Address);
        Assert.Equal(new HostPort("127.0.0.1", 17445), m.AdminEndpoint);
        Assert.Equal("t14gen2", m.Answer.Name);
        Assert.Contains(false, seen);
        Assert.Contains(true, seen);
    }

    [Fact]
    public async Task NobodyAnswering()
    {
        using var silent = new UdpClient(new IPEndPoint(IPAddress.Loopback, 0));
        var found = await Discovery.FindAsync(Pki.CaPem, TimeSpan.FromMilliseconds(500), default, [(IPEndPoint)silent.Client.LocalEndPoint!]);
        Assert.Empty(found);
    }
}
