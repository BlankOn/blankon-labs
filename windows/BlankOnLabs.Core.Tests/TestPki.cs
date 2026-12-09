using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using BlankOnLabs.Core.Connection;

namespace BlankOnLabs.Core.Tests;

/// <summary>A throwaway lab CA with a master and a teacher certificate, like the master's pki.rs makes.</summary>
public sealed class TestPki
{
    public const string ServerAuth = "1.3.6.1.5.5.7.3.1";
    public const string ClientAuth = "1.3.6.1.5.5.7.3.2";

    public TestPki(string caName = "BlankOn Labs CA")
    {
        CaKey = ECDsa.Create(ECCurve.NamedCurves.nistP256);
        var req = new CertificateRequest($"CN={caName}", CaKey, HashAlgorithmName.SHA256);
        req.CertificateExtensions.Add(new X509BasicConstraintsExtension(true, false, 0, true));
        req.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.KeyCertSign | X509KeyUsageFlags.CrlSign, true));
        Ca = req.CreateSelfSigned(DateTimeOffset.UtcNow.AddDays(-1), DateTimeOffset.UtcNow.AddYears(10));
        CaPem = Ca.ExportCertificatePem();
        (Server, ServerPem, ServerKeyPem) = Issue("BlankOn Labs master", ["blankonlabs-master", "localhost"], ServerAuth);
        (Client, ClientPem, ClientKeyPem) = Issue("teacher budi", [], ClientAuth);
    }

    public ECDsa CaKey { get; }
    public X509Certificate2 Ca { get; }
    public string CaPem { get; }
    public X509Certificate2 Server { get; }
    public string ServerPem { get; }
    public string ServerKeyPem { get; }
    public X509Certificate2 Client { get; }
    public string ClientPem { get; }
    public string ClientKeyPem { get; }

    /// <summary>A certificate signed by this CA, with its private key.</summary>
    public (X509Certificate2 Cert, string CertPem, string KeyPem) Issue(string cn, IEnumerable<string> dnsNames, string? eku)
    {
        var key = ECDsa.Create(ECCurve.NamedCurves.nistP256);
        var req = new CertificateRequest($"CN={cn}", key, HashAlgorithmName.SHA256);
        var san = new SubjectAlternativeNameBuilder();
        var any = false;
        foreach (var n in dnsNames)
        {
            san.AddDnsName(n);
            any = true;
        }
        if (any)
        {
            req.CertificateExtensions.Add(san.Build());
        }
        if (eku is not null)
        {
            req.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension([new Oid(eku)], false));
        }
        var serial = RandomNumberGenerator.GetBytes(12);
        using var pub = req.Create(Ca, DateTimeOffset.UtcNow.AddDays(-1), DateTimeOffset.UtcNow.AddYears(5), serial);
        var withKey = pub.CopyWithPrivateKey(key);
        return (withKey, pub.ExportCertificatePem(), key.ExportPkcs8PrivateKeyPem());
    }

    /// <summary>The JSON of a connection file for teacher budi.</summary>
    public string ConnectionJson(IEnumerable<string>? addresses = null, int adminPort = 7445) =>
        new ConnectionFile
        {
            Teacher = "budi",
            MasterName = "t14gen2",
            Addresses = (addresses ?? ["192.168.18.240:7445", "t14gen2.local:7445"]).ToList(),
            AdminPort = adminPort,
            CaPem = CaPem,
            CertPem = ClientPem,
            KeyPem = ClientKeyPem,
        }.ToJson();

    public ConnectionFile Connection(IEnumerable<string>? addresses = null, int adminPort = 7445) =>
        ConnectionFile.Parse(ConnectionJson(addresses, adminPort));
}
