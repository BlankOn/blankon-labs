using System.Net.Security;
using System.Net.Sockets;
using System.Security.Cryptography.X509Certificates;

namespace BlankOnLabs.Core.Connection;

/// <summary>
/// TLS to the master's Admin service: trust only the lab CA, require the
/// name "blankonlabs-master" in the server certificate (whatever address is dialled,
/// like agents do), and present the teacher's certificate.
/// </summary>
public static class MasterTls
{
    /// <summary>The DNS name every master certificate carries.</summary>
    public const string ServerName = "blankonlabs-master";

    private const string ServerAuthOid = "1.3.6.1.5.5.7.3.1";

    /// <summary>
    /// Checks a server certificate against the lab CA. Returns null if it is
    /// good, else why not (for people).
    /// </summary>
    public static string? CheckServerCertificate(X509Certificate2 server, X509Certificate2 ca, IEnumerable<X509Certificate2>? intermediates = null)
    {
        using var chain = new X509Chain();
        chain.ChainPolicy.TrustMode = X509ChainTrustMode.CustomRootTrust;
        chain.ChainPolicy.CustomTrustStore.Add(ca);
        chain.ChainPolicy.RevocationMode = X509RevocationMode.NoCheck;
        chain.ChainPolicy.VerificationFlags = X509VerificationFlags.NoFlag;
        chain.ChainPolicy.DisableCertificateDownloads = true;
        if (intermediates is not null)
        {
            foreach (var c in intermediates)
            {
                if (!c.RawDataMemory.Span.SequenceEqual(server.RawDataMemory.Span))
                {
                    chain.ChainPolicy.ExtraStore.Add(c);
                }
            }
        }
        if (!chain.Build(server))
        {
            var why = string.Join("; ", chain.ChainStatus.Select(s => s.StatusInformation.Trim()).Where(s => s.Length > 0).Distinct());
            var flags = chain.ChainStatus.Aggregate(X509ChainStatusFlags.NoError, (a, s) => a | s.Status);
            if ((flags & (X509ChainStatusFlags.UntrustedRoot | X509ChainStatusFlags.PartialChain | X509ChainStatusFlags.NotSignatureValid)) != 0)
            {
                return "The master’s certificate isn’t from your lab. This connection file belongs to another master, or someone else answered at this address.";
            }
            if ((flags & X509ChainStatusFlags.NotTimeValid) != 0)
            {
                return "The master’s certificate isn’t valid yet or any more. Is this computer’s date and time right?";
            }
            return $"The master’s certificate isn’t valid: {(why.Length > 0 ? why : "unknown problem")}.";
        }
        // The root must be our CA itself, not just any certificate with its name.
        var root = chain.ChainElements[^1].Certificate;
        if (!root.RawDataMemory.Span.SequenceEqual(ca.RawDataMemory.Span))
        {
            return "The master’s certificate isn’t from your lab.";
        }
        if (!HasDnsName(server, ServerName))
        {
            return $"The certificate that answered isn’t a lab master’s (it doesn’t carry the name “{ServerName}”).";
        }
        // Nodes' and teachers' certificates come from the same CA: only a
        // server certificate may answer as the master.
        foreach (var ext in server.Extensions.OfType<X509EnhancedKeyUsageExtension>())
        {
            if (!ext.EnhancedKeyUsages.Cast<System.Security.Cryptography.Oid>().Any(o => o.Value == ServerAuthOid))
            {
                return "The certificate that answered isn’t a lab master’s (it isn’t a server certificate).";
            }
        }
        return null;
    }

    /// <summary>Whether the certificate's subject alternative names include <paramref name="name"/>.</summary>
    public static bool HasDnsName(X509Certificate2 cert, string name)
    {
        foreach (var ext in cert.Extensions)
        {
            if (ext is X509SubjectAlternativeNameExtension san)
            {
                if (san.EnumerateDnsNames().Any(n => string.Equals(n, name, StringComparison.OrdinalIgnoreCase)))
                {
                    return true;
                }
            }
            else if (ext.Oid?.Value == "2.5.29.17")
            {
                var parsed = new X509SubjectAlternativeNameExtension(ext.RawData, ext.Critical);
                if (parsed.EnumerateDnsNames().Any(n => string.Equals(n, name, StringComparison.OrdinalIgnoreCase)))
                {
                    return true;
                }
            }
        }
        return false;
    }

    /// <summary>
    /// An HTTP/2 handler that connects to <paramref name="target"/> whatever
    /// the request URI says, and does the lab's TLS. Certificate problems are
    /// reported through <paramref name="onCertificateProblem"/> (TLS errors
    /// themselves don't say why a certificate was refused).
    /// </summary>
    public static SocketsHttpHandler CreateHandler(
        HostPort target,
        X509Certificate2 ca,
        X509Certificate2 client,
        Action<string>? onCertificateProblem = null,
        TimeSpan? connectTimeout = null)
    {
        var clientCerts = new X509CertificateCollection { client };
        return new SocketsHttpHandler
        {
            UseProxy = false,
            AllowAutoRedirect = false,
            UseCookies = false,
            ConnectTimeout = connectTimeout ?? TimeSpan.FromSeconds(6),
            EnableMultipleHttp2Connections = true,
            PooledConnectionIdleTimeout = Timeout.InfiniteTimeSpan,
            // Notices a master that vanished (Wi-Fi gone, laptop asleep)
            // while Watch waits quietly.
            KeepAlivePingDelay = TimeSpan.FromSeconds(20),
            KeepAlivePingTimeout = TimeSpan.FromSeconds(15),
            KeepAlivePingPolicy = HttpKeepAlivePingPolicy.Always,
            ConnectCallback = async (_, ct) =>
            {
                var socket = new Socket(SocketType.Stream, ProtocolType.Tcp) { NoDelay = true };
                try
                {
                    await socket.ConnectAsync(target.Host, target.Port, ct).ConfigureAwait(false);
                    return new NetworkStream(socket, ownsSocket: true);
                }
                catch
                {
                    socket.Dispose();
                    throw;
                }
            },
            SslOptions = new SslClientAuthenticationOptions
            {
                TargetHost = ServerName,
                ClientCertificates = clientCerts,
                // Always offer our certificate, whatever CA names the server lists.
                LocalCertificateSelectionCallback = (_, _, _, _, _) => client,
                CertificateRevocationCheckMode = X509RevocationMode.NoCheck,
                RemoteCertificateValidationCallback = (_, cert, chain, _) =>
                {
                    if (cert is null)
                    {
                        onCertificateProblem?.Invoke("The master sent no certificate.");
                        return false;
                    }
                    var server = cert as X509Certificate2 ?? X509CertificateLoader.LoadCertificate(cert.GetRawCertData());
                    var extra = chain?.ChainElements.Select(e => e.Certificate).ToList();
                    var problem = CheckServerCertificate(server, ca, extra);
                    if (problem is not null)
                    {
                        onCertificateProblem?.Invoke(problem);
                    }
                    return problem is null;
                },
            },
        };
    }
}
