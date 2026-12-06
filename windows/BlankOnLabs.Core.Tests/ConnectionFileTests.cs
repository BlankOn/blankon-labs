using System.Text.Json.Nodes;
using BlankOnLabs.Core.Connection;

namespace BlankOnLabs.Core.Tests;

public class ConnectionFileTests
{
    private static readonly TestPki Pki = new();

    private static string With(Action<JsonObject> change)
    {
        var o = JsonNode.Parse(Pki.ConnectionJson())!.AsObject();
        change(o);
        return o.ToJsonString();
    }

    private static string ParseError(string json) =>
        Assert.Throws<ConnectionFileException>(() => ConnectionFile.Parse(json)).Message;

    [Fact]
    public void ParsesAValidFile()
    {
        var f = ConnectionFile.Parse(Pki.ConnectionJson());
        Assert.Equal("budi", f.Teacher);
        Assert.Equal("t14gen2", f.MasterName);
        Assert.Equal(["192.168.18.240:7445", "t14gen2.local:7445"], f.Addresses);
        Assert.Equal(7445, f.AdminPort);
        Assert.Equal("budi on t14gen2", f.DisplayName);
        Assert.Equal(Discovery.CaFingerprint(Pki.CaPem), f.CaFingerprint);
    }

    [Fact]
    public void ParsesTheDocumentedExampleShape()
    {
        var json = $$"""
            {"format":"blankonlabs-connection","version":1,"teacher":"budi","master_name":"t14gen2",
             "addresses":["192.168.18.240:7445","t14gen2.local:7445"],"admin_port":7445,
             "ca_pem":{{JsonValue.Create(Pki.CaPem).ToJsonString()}},
             "cert_pem":{{JsonValue.Create(Pki.ClientPem).ToJsonString()}},
             "key_pem":{{JsonValue.Create(Pki.ClientKeyPem).ToJsonString()}},
             "some_future_field": true}
            """;
        Assert.Equal("budi", ConnectionFile.Parse(json).Teacher);
    }

    [Fact]
    public void AddressesWithoutPortGetTheAdminPortAndRepeatsGo()
    {
        var f = ConnectionFile.Parse(With(o =>
        {
            o["admin_port"] = 17445;
            o["addresses"] = new JsonArray("10.0.0.5", "10.0.0.5:17445", "  ", "[fe80::1]:9000", "fe80::2");
        }));
        Assert.Equal(["10.0.0.5:17445", "[fe80::1]:9000", "[fe80::2]:17445"], f.Addresses);
    }

    [Fact]
    public void MissingAdminPortMeans7445()
    {
        var f = ConnectionFile.Parse(With(o => o.Remove("admin_port")));
        Assert.Equal(7445, f.AdminPort);
    }

    [Fact]
    public void RejectsOtherFiles()
    {
        Assert.Contains("isn’t valid JSON", ParseError("not json"));
        Assert.Contains("isn’t a BlankOn Labs connection file", ParseError("[1,2]"));
        Assert.Contains("isn’t a BlankOn Labs connection file", ParseError(With(o => o["format"] = "something-else")));
        Assert.Contains("newer BlankOn Labs", ParseError(With(o => o["version"] = 2)));
        Assert.Contains("no valid version", ParseError(With(o => o.Remove("version"))));
    }

    [Fact]
    public void SaysWhatIsMissing()
    {
        Assert.Contains("teacher", ParseError(With(o => o.Remove("teacher"))));
        Assert.Contains("ca_pem", ParseError(With(o => o["ca_pem"] = "")));
        Assert.Contains("cert_pem", ParseError(With(o => o.Remove("cert_pem"))));
        Assert.Contains("key_pem", ParseError(With(o => o.Remove("key_pem"))));
    }

    [Fact]
    public void RejectsBadAddressesAndPorts()
    {
        Assert.Contains("invalid address", ParseError(With(o => o["addresses"] = new JsonArray("host:notaport"))));
        Assert.Contains("invalid address", ParseError(With(o => o["addresses"] = new JsonArray("host:70000"))));
        Assert.Contains("invalid port", ParseError(With(o => o["admin_port"] = 0)));
    }

    [Fact]
    public void RejectsDamagedCertificatesAndMismatchedKeys()
    {
        Assert.Contains("lab’s certificate", ParseError(With(o => o["ca_pem"] = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----")));
        var other = new TestPki();
        Assert.Contains("Your certificate or key", ParseError(With(o => o["key_pem"] = other.ClientKeyPem)));
        Assert.Contains("Your certificate or key", ParseError(With(o => o["cert_pem"] = "garbage")));
    }

    [Fact]
    public void RoundTripsThroughJson()
    {
        var f = Pki.Connection();
        var again = ConnectionFile.Parse(f.ToJson());
        Assert.Equal(f.Teacher, again.Teacher);
        Assert.Equal(f.Addresses, again.Addresses);
        Assert.Equal(f.KeyPem, again.KeyPem);
    }

    [Fact]
    public void ClientCertificateHasItsKeyAlsoAfterPkcs12()
    {
        var f = Pki.Connection();
        using var direct = f.LoadClientCertificate(reimport: false);
        using var viaPfx = f.LoadClientCertificate(reimport: true);
        Assert.True(direct.HasPrivateKey);
        Assert.True(viaPfx.HasPrivateKey);
        Assert.Equal(direct.Thumbprint, viaPfx.Thumbprint);
        using var ca = f.LoadCa();
        Assert.Equal(Pki.Ca.Thumbprint, ca.Thumbprint);
    }

    [Theory]
    [InlineData("192.168.1.5:7445", 1, "192.168.1.5", 7445)]
    [InlineData("t14gen2.local", 7445, "t14gen2.local", 7445)]
    [InlineData("[::1]:17445", 1, "::1", 17445)]
    [InlineData("::1", 7445, "::1", 7445)]
    public void HostPortParses(string text, int def, string host, int port)
    {
        Assert.True(HostPort.TryParse(text, def, out var hp));
        Assert.Equal(new HostPort(host, port), hp);
    }

    [Theory]
    [InlineData("")]
    [InlineData(":7445")]
    [InlineData("a b:1")]
    [InlineData("[::1")]
    [InlineData("[nothost]:1")]
    [InlineData("http://x:1")]
    public void HostPortRejects(string text) => Assert.False(HostPort.TryParse(text, 7445, out _));
}
