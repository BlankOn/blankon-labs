// BlankOn Labs probe: connects with a connection file and prints what the
// master knows. Usage:
//   BlankOnLabs.Probe <file.blankonlabs> [--address host:port]... [--watch <seconds>] [--discover]
//     --address   try this address first (repeatable), e.g. 127.0.0.1:17445
//     --watch     follow change notifications for that long (default 3)
//     --discover  only broadcast the discovery question and print answers
//     --discover-at host:port  ask there instead of broadcasting (also when connecting)
using System.Diagnostics;
using BlankOnLabs.Core;
using BlankOnLabs.Core.Connection;
using Blankonlabs.V1;

if (args.Length == 0 || args[0] is "-h" or "--help")
{
    Console.Error.WriteLine("usage: BlankOnLabs.Probe <file.blankonlabs> [--address host:port]... [--watch <seconds>] [--discover]");
    return 2;
}

ConnectionFile file;
try
{
    file = ConnectionFile.Parse(File.ReadAllText(args[0]));
}
catch (Exception e) when (e is ConnectionFileException or IOException)
{
    Console.Error.WriteLine($"Can’t read {args[0]}: {e.Message}");
    return 1;
}

var extra = new List<string>();
var watchSeconds = 3.0;
var discoverOnly = false;
List<System.Net.IPEndPoint>? discoverAt = null;
for (var i = 1; i < args.Length; i++)
{
    switch (args[i])
    {
        case "--address" when i + 1 < args.Length:
            extra.Add(args[++i]);
            break;
        case "--watch" when i + 1 < args.Length:
            watchSeconds = double.Parse(args[++i], System.Globalization.CultureInfo.InvariantCulture);
            break;
        case "--discover-at" when i + 1 < args.Length:
            (discoverAt ??= []).Add(System.Net.IPEndPoint.Parse(args[++i]));
            break;
        case "--discover":
            discoverOnly = true;
            break;
        default:
            Console.Error.WriteLine($"unknown argument {args[i]}");
            return 2;
    }
}

Console.WriteLine($"Connection: {file.DisplayName}");
Console.WriteLine($"  addresses: {string.Join(", ", file.Addresses)} (admin port {file.AdminPort})");
Console.WriteLine($"  lab CA:    {file.CaFingerprint}");

if (discoverOnly)
{
    var targets = discoverAt ?? Discovery.BroadcastAddresses().Select(a => new System.Net.IPEndPoint(a, Discovery.Port)).ToList();
    Console.WriteLine($"Asking {string.Join(", ", targets)}…");
    var found = await Discovery.FindAsync(file.CaPem, TimeSpan.FromSeconds(3), targets: targets,
        onAnswer: (ip, a, ours) => Console.WriteLine($"  answer from {ip}: name={a.Name} admin={a.AdminPort} ca={a.Ca[..Math.Min(12, a.Ca.Length)]}… {(ours ? "OUR LAB" : "another lab: ignored")}"));
    Console.WriteLine(found.Count == 0 ? "No master of this lab answered." : string.Join("\n", found.Select(f => $"  {f.Address} → {f.AdminEndpoint} ({f.Answer.Name})")));
    return found.Count == 0 ? 1 : 0;
}

if (extra.Count > 0)
{
    file = file with { Addresses = extra.Concat(file.Addresses).ToList() };
}

var sw = Stopwatch.StartNew();
var connector = new Connector(discoverAt is null ? null : (ca, t, ct) => Discovery.FindAsync(ca, t, ct, discoverAt, firstOnly: true)) { Progress = new Progress<string>(m => Console.WriteLine($"  … {m}")) };
MasterClient client;
try
{
    client = await connector.ConnectAsync(file, null);
}
catch (MasterException e)
{
    Console.Error.WriteLine(e.Message);
    return 1;
}
using var _ = client;
Console.WriteLine($"Connected to {client.Address} in {sw.ElapsedMilliseconds} ms");
if (connector.Who is { } who)
{
    Console.WriteLine($"WhoAmI: {who.Who} on {who.MasterName}");
}

try
{
    var d = await client.LoadAsync();
    Console.WriteLine($"\nComputers ({d.Nodes.Count}):");
    foreach (var room in d.Rooms())
    {
        Console.WriteLine($"  {room} — {Fmt.RoomSummary(d.Room(room))}");
        foreach (var n in d.Room(room))
        {
            var job = d.ActiveJob(n.Id);
            Console.WriteLine($"    {(n.Online ? "●" : "○")} {n.Name}: {Fmt.NodeSubtitle(n)}{(job is null ? "" : "  [" + Fmt.NodeActivity(job) + "]")}");
        }
    }
    Console.WriteLine(d.Pin is { } p ? $"PIN: {Texts.PinBanner(p)}" : "PIN: none running");
    Console.WriteLine($"\nVirtual machines ({d.Vms.Count}):");
    foreach (var v in d.Vms)
    {
        Console.WriteLine($"  {v.Name}: {Fmt.VmSpecs(v)}");
        foreach (var s in v.Snapshots)
        {
            Console.WriteLine($"    snapshot {s.Label}: {Fmt.SnapshotSubtitle(s)}");
        }
    }
    Console.WriteLine($"\nDeploys ({d.Deploys.Count}):");
    foreach (var dep in d.Deploys.Take(10))
    {
        Console.WriteLine($"  {Fmt.DeployStateTitle(dep)} — {Fmt.DeploySummary(dep)}");
    }
    Console.WriteLine($"\nJobs ({d.Jobs.Count}):");
    foreach (var j in d.Jobs.Take(20))
    {
        Console.WriteLine($"  {Fmt.JobRowTitle(j)}: {Fmt.JobSubtitle(j)}");
    }
}
catch (MasterException e)
{
    Console.Error.WriteLine($"Loading failed: {e.Message}");
    return 1;
}

if (watchSeconds > 0)
{
    Console.WriteLine($"\nWatching for {watchSeconds} s…");
    using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(watchSeconds));
    var events = 0;
    try
    {
        await foreach (var kind in client.WatchAsync(cts.Token))
        {
            events++;
            Console.WriteLine($"  event: {kind}");
        }
        Console.WriteLine("  the master closed the stream");
    }
    catch (OperationCanceledException)
    {
        Console.WriteLine($"  watch ok ({events} events)");
    }
    catch (MasterException e)
    {
        Console.Error.WriteLine($"  watch failed: {e.Message}");
        return 1;
    }
}
return 0;
