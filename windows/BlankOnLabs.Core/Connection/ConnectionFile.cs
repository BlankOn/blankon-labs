using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace BlankOnLabs.Core.Connection;

/// <summary>A connection file could not be read; the message is for people.</summary>
public sealed class ConnectionFileException(string message, Exception? inner = null) : Exception(message, inner);

/// <summary>
/// A teacher's connection to a master: where it is and the certificates to
/// prove who both sides are. The lab admin makes it on the master with
/// <c>blankonlabs-ctl teacher add &lt;name&gt; --out &lt;file&gt;</c>; it is a JSON file
/// ending in <c>.blankonlabs</c>.
/// </summary>
public sealed record ConnectionFile
{
    public const string FormatName = "blankonlabs-connection";
    public const int CurrentVersion = 1;
    public const int DefaultAdminPort = 7445;
    public const string Extension = ".blankonlabs";

    public required string Teacher { get; init; }
    public required string MasterName { get; init; }
    /// <summary>"host:port" (or "[v6]:port"), in the order to try them.</summary>
    public required IReadOnlyList<string> Addresses { get; init; }
    public int AdminPort { get; init; } = DefaultAdminPort;
    public required string CaPem { get; init; }
    public required string CertPem { get; init; }
    public required string KeyPem { get; init; }

    /// <summary>What a master announces as <c>ca=</c> in discovery answers.</summary>
    public string CaFingerprint => Discovery.CaFingerprint(CaPem);

    /// <summary>"budi on t14gen2".</summary>
    public string DisplayName => $"{Teacher} on {MasterName}";

    /// <summary>Reads and checks a connection file's text.</summary>
    /// <exception cref="ConnectionFileException">with a message for people.</exception>
    public static ConnectionFile Parse(string json)
    {
        JsonNode? root;
        try
        {
            root = JsonNode.Parse(json, documentOptions: new JsonDocumentOptions { AllowTrailingCommas = true });
        }
        catch (JsonException e)
        {
            throw new ConnectionFileException("This isn’t a BlankOn Labs connection file (it isn’t valid JSON).", e);
        }
        if (root is not JsonObject o || Str(o, "format") != FormatName)
        {
            throw new ConnectionFileException("This isn’t a BlankOn Labs connection file.");
        }
        var version = Int(o, "version") ?? 0;
        if (version < 1)
        {
            throw new ConnectionFileException("This connection file has no valid version.");
        }
        if (version > CurrentVersion)
        {
            throw new ConnectionFileException("This connection file was made by a newer BlankOn Labs. Update this app.");
        }

        var adminPort = Int(o, "admin_port") ?? DefaultAdminPort;
        if (adminPort is < 1 or > 65535)
        {
            throw new ConnectionFileException($"The connection file has an invalid port ({adminPort}).");
        }
        var addresses = new List<string>();
        if (o["addresses"] is JsonArray arr)
        {
            foreach (var a in arr)
            {
                var s = a is JsonValue v && v.TryGetValue<string>(out var str) ? str.Trim() : null;
                if (string.IsNullOrEmpty(s))
                {
                    continue;
                }
                if (!HostPort.TryParse(s, adminPort, out var hp))
                {
                    throw new ConnectionFileException($"The connection file has an invalid address: “{s}”.");
                }
                var text = hp.ToString();
                if (!addresses.Contains(text, StringComparer.OrdinalIgnoreCase))
                {
                    addresses.Add(text);
                }
            }
        }

        var f = new ConnectionFile
        {
            Teacher = Required(o, "teacher", "the teacher’s name"),
            MasterName = Str(o, "master_name")?.Trim() is { Length: > 0 } m ? m : "the master",
            Addresses = addresses,
            AdminPort = adminPort,
            CaPem = Required(o, "ca_pem", "the lab’s certificate"),
            CertPem = Required(o, "cert_pem", "your certificate"),
            KeyPem = Required(o, "key_pem", "your key"),
        };
        f.Validate();
        return f;
    }

    /// <summary>Checks the certificates and the key; throws <see cref="ConnectionFileException"/>.</summary>
    public void Validate()
    {
        X509Certificate2 ca;
        try
        {
            ca = Pem.LoadCertificate(CaPem);
        }
        catch (Exception e) when (e is CryptographicException or FormatException or ArgumentException)
        {
            throw new ConnectionFileException("The lab’s certificate in the connection file is damaged.", e);
        }
        using (ca)
        {
            try
            {
                using var client = LoadClientCertificate(reimport: false);
            }
            catch (Exception e) when (e is CryptographicException or FormatException or ArgumentException)
            {
                throw new ConnectionFileException("Your certificate or key in the connection file is damaged.", e);
            }
        }
    }

    /// <summary>The lab CA: the only certificate the master's may chain to.</summary>
    public X509Certificate2 LoadCa() => Pem.LoadCertificate(CaPem);

    /// <summary>
    /// The teacher's certificate with its private key, ready for TLS. On
    /// Windows SChannel can't use a key that only lives in memory (as
    /// CreateFromPem makes it), so the pair goes through PKCS#12 once.
    /// </summary>
    public X509Certificate2 LoadClientCertificate() => LoadClientCertificate(OperatingSystem.IsWindows());

    internal X509Certificate2 LoadClientCertificate(bool reimport)
    {
        var cert = X509Certificate2.CreateFromPem(CertPem, KeyPem);
        if (!reimport)
        {
            return cert;
        }
        using (cert)
        {
            var pfx = cert.Export(X509ContentType.Pkcs12);
            try
            {
                return X509CertificateLoader.LoadPkcs12(pfx, null, X509KeyStorageFlags.UserKeySet);
            }
            finally
            {
                CryptographicOperations.ZeroMemory(pfx);
            }
        }
    }

    public string ToJson() => ToJsonObject(includeKey: true).ToJsonString(JsonOpts);

    internal JsonObject ToJsonObject(bool includeKey)
    {
        var o = new JsonObject
        {
            ["format"] = FormatName,
            ["version"] = CurrentVersion,
            ["teacher"] = Teacher,
            ["master_name"] = MasterName,
            ["addresses"] = new JsonArray(Addresses.Select(a => (JsonNode)JsonValue.Create(a)!).ToArray()),
            ["admin_port"] = AdminPort,
            ["ca_pem"] = CaPem,
            ["cert_pem"] = CertPem,
        };
        if (includeKey)
        {
            o["key_pem"] = KeyPem;
        }
        return o;
    }

    internal static readonly JsonSerializerOptions JsonOpts = new() { WriteIndented = true };

    private static string? Str(JsonObject o, string key) =>
        o[key] is JsonValue v && v.TryGetValue<string>(out var s) ? s : null;

    private static int? Int(JsonObject o, string key)
    {
        if (o[key] is not JsonValue v)
        {
            return null;
        }
        if (v.TryGetValue<int>(out var i))
        {
            return i;
        }
        return v.TryGetValue<string>(out var s) && int.TryParse(s, out var j) ? j : null;
    }

    private static string Required(JsonObject o, string key, string what)
    {
        var s = Str(o, key)?.Trim();
        if (string.IsNullOrEmpty(s))
        {
            throw new ConnectionFileException($"The connection file is missing {what} ({key}).");
        }
        return s;
    }
}

/// <summary>PEM helpers.</summary>
public static class Pem
{
    /// <summary>The first CERTIFICATE block of <paramref name="pem"/>.</summary>
    public static X509Certificate2 LoadCertificate(string pem)
    {
        foreach (var der in Blocks(pem, "CERTIFICATE"))
        {
            return X509CertificateLoader.LoadCertificate(der);
        }
        throw new CryptographicException("no certificate in the PEM text");
    }

    /// <summary>Every block with the given label, decoded.</summary>
    public static IEnumerable<byte[]> Blocks(string pem, string label)
    {
        var rest = pem.AsMemory();
        var list = new List<byte[]>();
        while (PemEncoding.TryFind(rest.Span, out var fields))
        {
            var span = rest.Span;
            if (span[fields.Label].SequenceEqual(label))
            {
                list.Add(Convert.FromBase64String(span[fields.Base64Data].ToString()));
            }
            rest = rest[fields.Location.End..];
        }
        return list;
    }
}
