using System.Globalization;
using Blankonlabs.V1;

namespace BlankOnLabs.Core;

/// <summary>Text shown in the app (crates/gui/src/fmt.rs and friends). Plain words for teachers.</summary>
public static class Fmt
{
    private static readonly CultureInfo Inv = CultureInfo.InvariantCulture;

    public static long Now() => DateTimeOffset.UtcNow.ToUnixTimeSeconds();

    /// <summary>"just now", "5 min ago", "3 h ago", "yesterday", "2 days ago". 0 means never.</summary>
    public static string Ago(long t, long? now = null)
    {
        if (t == 0)
        {
            return "never";
        }
        var s = Math.Max(0, (now ?? Now()) - t);
        return s switch
        {
            < 60 => "just now",
            < 3600 => $"{s / 60} min ago",
            < 86400 => $"{s / 3600} h ago",
            < 2 * 86400 => "yesterday",
            _ => $"{s / 86400} days ago",
        };
    }

    /// <summary>"Reset to local-baseline", "Reboot", "Power off", "Install image-1-v3".</summary>
    public static string JobTitle(Job? job) => job?.KindCase switch
    {
        Job.KindOneofCase.ResetSystem => $"Reset to {job.ResetSystem.Image}",
        Job.KindOneofCase.Reboot => "Reboot",
        Job.KindOneofCase.Poweroff => "Power off",
        Job.KindOneofCase.InstallImage => $"Install {job.InstallImage.Image}",
        _ => "Unknown job",
    };

    /// <summary>What a node is busy with, for its row: "Resetting…", "Reboot waiting".</summary>
    public static string JobActivity(Job? job, JobState state)
    {
        var (doing, noun) = job?.KindCase switch
        {
            Job.KindOneofCase.ResetSystem => ("Resetting…", "Reset"),
            Job.KindOneofCase.Reboot => ("Rebooting…", "Reboot"),
            Job.KindOneofCase.Poweroff => ("Powering off…", "Power off"),
            Job.KindOneofCase.InstallImage => ("Receiving the new system…", "Install"),
            _ => ("Working…", "Job"),
        };
        return state == JobState.Queued ? $"{noun} waiting" : doing;
    }

    /// <summary>The activity text for a node's row, with the percent of a running job: "Receiving the new system… 45%".</summary>
    public static string NodeActivity(JobInfo j)
    {
        var text = JobActivity(j.Job, j.State);
        if (j.State == JobState.Running && j.Percent is > 0 and < 100)
        {
            text += $" {j.Percent}%";
        }
        return text;
    }

    public static string StateTitle(JobState s) => s switch
    {
        JobState.Queued => "Waiting for the computer",
        JobState.Dispatched => "Sent",
        JobState.Running => "Running",
        JobState.Succeeded => "Done",
        JobState.Failed => "Failed",
        _ => "Unknown",
    };

    /// <summary>"Running · 5 min ago · Receiving 3 of 9 GB" for the Jobs page.</summary>
    public static string JobSubtitle(JobInfo j, long? now = null)
    {
        var s = $"{StateTitle(j.State)} · {Ago(j.UpdatedAt, now)}";
        if (!string.IsNullOrEmpty(j.Message))
        {
            s += $" · {j.Message}";
        }
        return s;
    }

    /// <summary>"pc-01 — Reset to local-baseline".</summary>
    public static string JobRowTitle(JobInfo j) => $"{j.NodeName} — {JobTitle(j.Job)}";

    public static string Users(Facts f) => f.Users.Count == 0 ? "No one logged in" : $"In use by {string.Join(", ", f.Users)}";

    public static string NodeSubtitle(NodeInfo n, long? now = null) =>
        n.Online ? Users(n.FactsOrEmpty()) : $"Offline · last seen {Ago(n.LastSeen, now)}";

    /// <summary>Details for a node's tooltip.</summary>
    public static string NodeDetails(NodeInfo n)
    {
        var f = n.FactsOrEmpty();
        var lines = new List<string>
        {
            $"Host name: {f.Hostname}",
            $"System: {f.Os}",
            $"Kernel: {f.Kernel} ({f.Firmware.ToUpperInvariant()})",
            $"Root: {f.RootSubvol}  ·  {(f.Phase.Length == 0 ? "not adopted" : f.Phase)}",
            $"Images: {(f.Images.Count == 0 ? "none" : string.Join(", ", f.Images))}",
        };
        foreach (var l in f.Links)
        {
            var speed = l.SpeedMbps > 0 ? $", {l.SpeedMbps} Mb/s" : "";
            lines.Add($"Network: {l.Name} {l.Mac}{speed}");
        }
        lines.Add($"Agent: {f.AgentVersion}");
        return string.Join("\n", lines);
    }

    /// <summary>"482 913": easier to read out loud.</summary>
    public static string Pin(string p) => p.Length == 6 ? $"{p[..3]} {p[3..]}" : p;

    /// <summary>"13:05" for a unix time, local.</summary>
    public static string Clock(long t) => Local(t).ToString("HH:mm", Inv);

    /// <summary>"6 Dec, 14:20", local.</summary>
    public static string When(long t) => Local(t).ToString("d MMM, HH:mm", Inv);

    private static DateTimeOffset Local(long t) => DateTimeOffset.FromUnixTimeSeconds(t).ToLocalTime();

    /// <summary>"3 of 12 online · 2 in use · runs image-1-v3" for a room's heading.</summary>
    public static string RoomSummary(IReadOnlyList<NodeInfo> nodes)
    {
        var online = nodes.Count(n => n.Online);
        var inUse = nodes.Count(n => n.InUse());
        var d = $"{online} of {nodes.Count} online";
        if (inUse > 0)
        {
            d += $" · {inUse} in use";
        }
        // The image most of the room runs.
        var counts = new SortedDictionary<string, int>(StringComparer.Ordinal);
        foreach (var n in nodes)
        {
            var img = n.Facts?.SystemImage;
            if (!string.IsNullOrEmpty(img))
            {
                counts[img] = counts.GetValueOrDefault(img) + 1;
            }
        }
        if (counts.Count > 0)
        {
            // Rust's max_by_key returns the last of equal maxima.
            var best = counts.Aggregate((a, b) => b.Value >= a.Value ? b : a);
            d += best.Value == nodes.Count ? $" · runs {best.Key}" : $" · {best.Value} run {best.Key}";
        }
        return d;
    }

    // ------------------------------------------------------------------ VMs

    public static string VmStateText(VmState s) => s switch
    {
        VmState.Starting => "Starting…",
        VmState.Running => "Running",
        VmState.Paused => "Paused",
        VmState.Stopping => "Shutting down…",
        _ => "Off",
    };

    /// <summary>"1.5 GB", "42 GB".</summary>
    public static string Gb(ulong bytes)
    {
        var g = bytes / 1e9;
        return g < 10 ? g.ToString("0.0", Inv) + " GB" : g.ToString("0", Inv) + " GB";
    }

    /// <summary>"Running · 4 GB memory · 2 CPUs · 40 GB disk (6.1 GB used)", plus the busy text.</summary>
    public static string VmSpecs(VmInfo v)
    {
        var mem = v.MemoryMb % 1024 == 0 ? $"{v.MemoryMb / 1024} GB" : $"{v.MemoryMb} MB";
        var s = $"{VmStateText(v.State)} · {mem} memory · {v.Cpus} CPU{(v.Cpus == 1 ? "" : "s")} · {v.DiskGb} GB disk ({Gb(v.DiskUsedBytes)} used)";
        if (!string.IsNullOrEmpty(v.Busy))
        {
            s += $" · {v.Busy}";
        }
        return s;
    }

    /// <summary>"6 Dec, 14:20 · 3.2 GB · may miss the last seconds of changes".</summary>
    public static string SnapshotSubtitle(SnapshotInfo s) =>
        $"{When(s.Created)} · {Gb(s.SizeBytes)}{(s.Consistent ? "" : " · may miss the last seconds of changes")}";

    /// <summary>The file name of an ISO path on the master (either kind of slash).</summary>
    public static string FileName(string path)
    {
        var i = path.LastIndexOfAny(['/', '\\']);
        var name = i >= 0 ? path[(i + 1)..] : path;
        return name.Length == 0 ? path : name;
    }

    /// <summary>"image-1", "image-2", …: the first name not taken.</summary>
    public static string SuggestVmName(IEnumerable<string> taken)
    {
        var set = taken.ToHashSet();
        for (var i = 1; i < 100; i++)
        {
            var n = $"image-{i}";
            if (!set.Contains(n))
            {
                return n;
            }
        }
        return "";
    }

    // ------------------------------------------------------------- deploys

    public static string DeployStateTitle(DeployInfo d) => d.State switch
    {
        DeployState.Saving => $"Saving {d.Vm} as version {d.Version}",
        DeployState.Testing => "Trying it on one computer",
        DeployState.Sending => "Sending to the computers",
        DeployState.Done => $"Version {d.Version} is deployed",
        DeployState.Failed => "Deploy failed",
        _ => "Deploy",
    };

    public static bool DeployIsActive(DeployInfo d) => d.State is DeployState.Saving or DeployState.Testing or DeployState.Sending;

    /// <summary>One line for the VM page: "Version 3 to Lab 1 · 6 Dec, 14:20 · 6 of 6 computers have it".</summary>
    public static string DeploySummary(DeployInfo d)
    {
        var s = $"Version {d.Version} to {string.Join(", ", d.Rooms)} · {When(d.CreatedAt)}";
        if (!string.IsNullOrEmpty(d.Message))
        {
            s += $" · {d.Message}";
        }
        return s;
    }

    /// <summary>A computer's line in the deploy progress window.</summary>
    public static string DeployJobSubtitle(JobInfo j) => j.State switch
    {
        JobState.Queued => "Waiting for the computer to start",
        JobState.Dispatched => "Starting…",
        JobState.Running => string.IsNullOrEmpty(j.Message) ? $"{j.Percent}%" : j.Message,
        JobState.Succeeded or JobState.Failed => j.Message,
        _ => "",
    };

    /// <summary>"Lab 1": "12 computers · 10 online".</summary>
    public static string DeployRoomSubtitle(IReadOnlyList<NodeInfo> nodes) =>
        $"{nodes.Count} computer{(nodes.Count == 1 ? "" : "s")} · {nodes.Count(n => n.Online)} online";
}
