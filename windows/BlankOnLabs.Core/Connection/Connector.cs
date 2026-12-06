using System.Text;

namespace BlankOnLabs.Core.Connection;

/// <summary>
/// Finds a master that answers for a connection file: the address that
/// worked last time, then the file's addresses in order, then whatever
/// master of the lab answers a broadcast on the local network.
/// </summary>
public sealed class Connector
{
    public delegate Task<IReadOnlyList<FoundMaster>> DiscoverFunc(string caPem, TimeSpan timeout, CancellationToken ct);

    private readonly DiscoverFunc _discover;

    public Connector(DiscoverFunc? discover = null)
    {
        _discover = discover ?? ((ca, timeout, ct) => Discovery.FindAsync(ca, timeout, ct, firstOnly: true));
    }

    /// <summary>How long one address gets to answer.</summary>
    public TimeSpan AttemptTimeout { get; init; } = TimeSpan.FromSeconds(6);

    /// <summary>How long to listen for discovery answers.</summary>
    public TimeSpan DiscoveryTimeout { get; init; } = TimeSpan.FromSeconds(2.5);

    /// <summary>Reports what is being tried ("Trying 192.168.18.240:7445…").</summary>
    public IProgress<string>? Progress { get; init; }

    /// <summary>The master's WhoAmI answer from the last successful connect (null on old masters).</summary>
    public Blankonlabs.V1.WhoAmIReply? Who { get; private set; }

    /// <summary>The addresses to try, in order, without repeats.</summary>
    public static IReadOnlyList<HostPort> Candidates(ConnectionFile file, string? lastAddress)
    {
        var list = new List<HostPort>();
        void Add(string? s)
        {
            if (s is not null && HostPort.TryParse(s, file.AdminPort, out var hp) &&
                !list.Any(x => string.Equals(x.Host, hp.Host, StringComparison.OrdinalIgnoreCase) && x.Port == hp.Port))
            {
                list.Add(hp);
            }
        }
        Add(lastAddress);
        foreach (var a in file.Addresses)
        {
            Add(a);
        }
        return list;
    }

    /// <summary>
    /// A client whose master answered (check with a cheap call). Throws
    /// <see cref="MasterException"/> saying what every attempt ran into.
    /// </summary>
    public async Task<MasterClient> ConnectAsync(ConnectionFile file, string? lastAddress, CancellationToken ct = default)
    {
        var failures = new List<(string Address, string Why)>();
        MasterException? refused = null;

        async Task<MasterClient?> Try(HostPort address)
        {
            Progress?.Report($"Trying {address}…");
            var client = MasterClient.Create(file, address, AttemptTimeout);
            try
            {
                using var cts = CancellationTokenSource.CreateLinkedTokenSource(ct);
                cts.CancelAfter(AttemptTimeout + TimeSpan.FromSeconds(2));
                try
                {
                    Who = await client.WhoAmIAsync(cts.Token).ConfigureAwait(false);
                }
                catch (MasterException e) when (e.Code == Grpc.Core.StatusCode.Unimplemented)
                {
                    // A master from before teacher files: any cheap call will do.
                    await client.PinAsync(cts.Token).ConfigureAwait(false);
                    Who = null;
                }
                return client;
            }
            catch (MasterException e)
            {
                client.Dispose();
                ct.ThrowIfCancellationRequested();
                if (!e.IsConnectionProblem && e.Code != Grpc.Core.StatusCode.Cancelled)
                {
                    // It answered but said no (e.g. this teacher was removed): no use trying elsewhere.
                    refused ??= e;
                }
                failures.Add((address.ToString(), Strip(e.Message, address.ToString())));
                return null;
            }
            catch (OperationCanceledException) when (!ct.IsCancellationRequested)
            {
                client.Dispose();
                failures.Add((address.ToString(), "no answer in time"));
                return null;
            }
            catch
            {
                client.Dispose();
                throw;
            }
        }

        foreach (var a in Candidates(file, lastAddress))
        {
            if (await Try(a).ConfigureAwait(false) is { } c)
            {
                return c;
            }
            if (refused is not null)
            {
                throw refused;
            }
        }

        Progress?.Report($"Looking for {file.MasterName} on the network…");
        IReadOnlyList<FoundMaster> found;
        try
        {
            found = await _discover(file.CaPem, DiscoveryTimeout, ct).ConfigureAwait(false);
        }
        catch (Exception e) when (e is not OperationCanceledException)
        {
            found = [];
            failures.Add(("the local network", e.Message));
        }
        foreach (var m in found)
        {
            if (await Try(m.AdminEndpoint).ConfigureAwait(false) is { } c)
            {
                return c;
            }
            if (refused is not null)
            {
                throw refused;
            }
        }
        throw new MasterException(Explain(file, failures, found.Count), Grpc.Core.StatusCode.Unavailable);
    }

    private static string Strip(string message, string address)
    {
        var prefix = $"Can’t connect to the master at {address}: ";
        return message.StartsWith(prefix, StringComparison.Ordinal) ? message[prefix.Length..] : message;
    }

    internal static string Explain(ConnectionFile file, IReadOnlyList<(string Address, string Why)> failures, int discovered)
    {
        var sb = new StringBuilder();
        sb.Append($"Can’t reach {file.MasterName}.");
        foreach (var (address, why) in failures)
        {
            sb.Append($"\n• {address}: {why}");
        }
        if (discovered == 0)
        {
            sb.Append($"\n• No master of your lab answered on the local network.");
        }
        return sb.ToString();
    }
}
