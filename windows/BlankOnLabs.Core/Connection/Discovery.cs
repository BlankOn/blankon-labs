using System.Globalization;
using System.Net;
using System.Net.NetworkInformation;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Text;

namespace BlankOnLabs.Core.Connection;

/// <summary>A master's answer to the discovery question.</summary>
/// <param name="Port">TLS port for nodes' Session.</param>
/// <param name="PairPort">TCP port for pairing (and UDP port for discovery).</param>
/// <param name="Pairing">A PIN is running.</param>
/// <param name="Ca">Lowercase hex SHA-256 of the lab CA's PEM, trimmed.</param>
/// <param name="Name">The master's host name.</param>
/// <param name="AdminPort">TCP+TLS port of the Admin service (7445 if the master doesn't say).</param>
public sealed record DiscoveryAnswer(int Port, int PairPort, bool Pairing, string Ca, string Name, int AdminPort);

/// <summary>A master that answered, at the address it answered from.</summary>
public sealed record FoundMaster(IPAddress Address, DiscoveryAnswer Answer)
{
    public HostPort AdminEndpoint => new(Address.ToString(), Answer.AdminPort);
}

/// <summary>
/// Finding the master on the local network, as agents do
/// (crates/proto/src/discovery.rs): a UDP broadcast of
/// <c>BLANKONLABS? 1</c> to port 7444; every master answers. Answers are
/// hints, not trust: only those naming our lab's CA count, and TLS checks
/// the rest.
/// </summary>
public static class Discovery
{
    public const int Port = 7444;
    public const string QuestionText = "BLANKONLABS? 1";
    private const string AnswerPrefix = "BLANKONLABS! 1";

    public static ReadOnlySpan<byte> Question => "BLANKONLABS? 1"u8;

    /// <summary>Lowercase hex SHA-256 of the trimmed PEM text, as the master computes it.</summary>
    public static string CaFingerprint(string caPem) =>
        Convert.ToHexStringLower(SHA256.HashData(Encoding.UTF8.GetBytes(caPem.Trim())));

    /// <summary>Parses an answer; null if it isn't one (or is malformed).</summary>
    public static DiscoveryAnswer? Parse(ReadOnlySpan<byte> datagram)
    {
        string s;
        try
        {
            s = new UTF8Encoding(false, true).GetString(datagram);
        }
        catch (DecoderFallbackException)
        {
            return null;
        }
        if (!s.StartsWith(AnswerPrefix, StringComparison.Ordinal))
        {
            return null;
        }
        int port = 0, pair = 0, admin = ConnectionFile.DefaultAdminPort;
        var pairing = false;
        string ca = "", name = "";
        foreach (var kv in s[AnswerPrefix.Length..].Split((char[]?)null, StringSplitOptions.RemoveEmptyEntries))
        {
            var eq = kv.IndexOf('=');
            if (eq < 0)
            {
                return null;
            }
            var (k, v) = (kv[..eq], kv[(eq + 1)..]);
            switch (k)
            {
                case "port":
                    if (!TryPort(v, out port)) return null;
                    break;
                case "pair":
                    if (!TryPort(v, out pair)) return null;
                    break;
                case "admin":
                    if (!TryPort(v, out admin)) return null;
                    break;
                case "pin":
                    pairing = v == "1";
                    break;
                case "ca":
                    ca = v;
                    break;
                case "name":
                    name = v;
                    break;
                default:
                    break; // from a newer master
            }
        }
        return port != 0 && pair != 0 && admin != 0 ? new DiscoveryAnswer(port, pair, pairing, ca, name, admin) : null;
    }

    private static bool TryPort(string v, out int port) =>
        int.TryParse(v, NumberStyles.None, CultureInfo.InvariantCulture, out port) && port <= 65535;

    /// <summary>Whether an answer comes from a master of the lab whose CA is <paramref name="caPem"/>.</summary>
    public static bool IsOurLab(DiscoveryAnswer a, string caPem) =>
        string.Equals(a.Ca, CaFingerprint(caPem), StringComparison.Ordinal);

    /// <summary>The broadcast address of every IPv4 interface that is up, and 255.255.255.255.</summary>
    public static IReadOnlyList<IPAddress> BroadcastAddresses()
    {
        var list = new List<IPAddress>();
        try
        {
            foreach (var nic in NetworkInterface.GetAllNetworkInterfaces())
            {
                if (nic.OperationalStatus != OperationalStatus.Up || nic.NetworkInterfaceType == NetworkInterfaceType.Loopback)
                {
                    continue;
                }
                foreach (var u in nic.GetIPProperties().UnicastAddresses)
                {
                    if (u.Address.AddressFamily != AddressFamily.InterNetwork || u.IPv4Mask is null)
                    {
                        continue;
                    }
                    var b = Broadcast(u.Address, u.IPv4Mask);
                    if (!list.Contains(b))
                    {
                        list.Add(b);
                    }
                }
            }
        }
        catch (NetworkInformationException)
        {
            // Fall back to the limited broadcast below.
        }
        if (!list.Contains(IPAddress.Broadcast))
        {
            list.Add(IPAddress.Broadcast);
        }
        return list;
    }

    /// <summary>192.168.18.240 / 255.255.255.0 → 192.168.18.255.</summary>
    public static IPAddress Broadcast(IPAddress address, IPAddress mask)
    {
        var a = address.GetAddressBytes();
        var m = mask.GetAddressBytes();
        var b = new byte[4];
        for (var i = 0; i < 4; i++)
        {
            b[i] = (byte)(a[i] | ~m[i]);
        }
        return new IPAddress(b);
    }

    /// <summary>
    /// Asks the network for masters of our lab and collects answers for
    /// <paramref name="timeout"/>. Answers whose CA isn't ours are ignored.
    /// <paramref name="targets"/> overrides where the question goes (tests);
    /// <paramref name="firstOnly"/> returns as soon as one master answered;
    /// <paramref name="onAnswer"/> sees every answer and whether it is ours.
    /// </summary>
    public static async Task<IReadOnlyList<FoundMaster>> FindAsync(
        string caPem,
        TimeSpan timeout,
        CancellationToken ct = default,
        IReadOnlyList<IPEndPoint>? targets = null,
        bool firstOnly = false,
        Action<IPAddress, DiscoveryAnswer, bool>? onAnswer = null)
    {
        targets ??= BroadcastAddresses().Select(a => new IPEndPoint(a, Port)).ToList();
        var fingerprint = CaFingerprint(caPem);
        var found = new List<FoundMaster>();
        using var udp = new UdpClient(AddressFamily.InterNetwork);
        udp.EnableBroadcast = true;
        udp.Client.Bind(new IPEndPoint(IPAddress.Any, 0));
        using var cts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        cts.CancelAfter(timeout);

        // Ask a few times: UDP may be dropped.
        var asking = Task.Run(async () =>
        {
            for (var round = 0; round < 3 && !cts.IsCancellationRequested; round++)
            {
                foreach (var t in targets)
                {
                    try
                    {
                        await udp.SendAsync(Question.ToArray(), t, cts.Token).ConfigureAwait(false);
                    }
                    catch (SocketException)
                    {
                        // An interface without a route; others may work.
                    }
                    catch (OperationCanceledException)
                    {
                        return;
                    }
                }
                try
                {
                    await Task.Delay(400, cts.Token).ConfigureAwait(false);
                }
                catch (OperationCanceledException)
                {
                    return;
                }
            }
        }, CancellationToken.None);

        while (!cts.IsCancellationRequested)
        {
            UdpReceiveResult r;
            try
            {
                r = await udp.ReceiveAsync(cts.Token).ConfigureAwait(false);
            }
            catch (OperationCanceledException)
            {
                break;
            }
            catch (SocketException)
            {
                // E.g. ICMP port unreachable from a target (Windows reports it here).
                continue;
            }
            var a = Parse(r.Buffer);
            if (a is null)
            {
                continue;
            }
            var ip = r.RemoteEndPoint.Address.IsIPv4MappedToIPv6 ? r.RemoteEndPoint.Address.MapToIPv4() : r.RemoteEndPoint.Address;
            var ours = string.Equals(a.Ca, fingerprint, StringComparison.Ordinal);
            onAnswer?.Invoke(ip, a, ours);
            if (!ours)
            {
                continue;
            }
            if (!found.Any(f => f.Address.Equals(ip)))
            {
                found.Add(new FoundMaster(ip, a));
                if (firstOnly)
                {
                    break;
                }
            }
        }
        cts.Cancel();
        await asking.ConfigureAwait(false);
        ct.ThrowIfCancellationRequested();
        return found;
    }
}
