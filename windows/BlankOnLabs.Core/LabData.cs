using Blankonlabs.V1;

namespace BlankOnLabs.Core;

/// <summary>A snapshot of what the master knows, as the app shows it (crates/gui/src/ui.rs, <c>Data</c>).</summary>
public sealed record LabData(
    IReadOnlyList<NodeInfo> Nodes,
    PinInfo? Pin,
    IReadOnlyList<JobInfo> Jobs,
    IReadOnlyList<VmInfo> Vms,
    IReadOnlyList<DeployInfo> Deploys)
{
    public static readonly LabData Empty = new([], null, [], [], []);

    public NodeInfo? Node(string name) => Nodes.FirstOrDefault(n => n.Name == name);

    public IReadOnlyList<NodeInfo> Room(string room) => Nodes.Where(n => n.Room == room).ToList();

    /// <summary>Room names, sorted (ordinal, like the GTK app).</summary>
    public IReadOnlyList<string> Rooms() => Nodes.Select(n => n.Room).Distinct().Order(StringComparer.Ordinal).ToList();

    public VmInfo? Vm(string name) => Vms.FirstOrDefault(v => v.Name == name);

    /// <summary>The newest unfinished job of a node.</summary>
    public JobInfo? ActiveJob(string nodeId) => Jobs.FirstOrDefault(j => j.NodeId == nodeId && !j.State.IsDone());

    /// <summary>The newest deploy of a VM.</summary>
    public DeployInfo? LatestDeploy(string vm) => Deploys.FirstOrDefault(d => d.Vm == vm);

    public DeployInfo? Deploy(long id) => Deploys.FirstOrDefault(d => d.Id == id);

    /// <summary>The jobs a deploy started.</summary>
    public IReadOnlyList<JobInfo> DeployJobs(DeployInfo d) => Jobs.Where(j => d.JobIds.Contains(j.Id)).ToList();

    /// <summary>
    /// What the computers page is built from: it is rebuilt only when this
    /// changes, other updates go into the existing rows (so open menus stay).
    /// </summary>
    public string ComputersShape() => string.Join("\n", Nodes.Select(n => $"{n.Room}:{n.Name}"));

    /// <summary>Same for the VMs page (crates/gui/src/vms.rs, <c>shape</c>).</summary>
    public string VmsShape() => string.Join("\n", Vms.Select(v =>
    {
        var d = LatestDeploy(v.Name);
        var deploy = d is null ? "None" : $"{d.Id}:{Fmt.DeployIsActive(d)}";
        return $"{v.Name}|{(int)v.State}|{v.Iso}|{v.MemoryMb}|{v.DiskGb}|{string.Join(",", v.Snapshots.Select(s => s.Id))}|{v.Busy}|{deploy}";
    }));
}

/// <summary>Which computers an action is for: one by name, or a whole room.</summary>
public sealed record Scope(bool IsRoom, string Name)
{
    public static Scope Node(string name) => new(false, name);
    public static Scope Room(string room) => new(true, room);

    public IReadOnlyList<NodeInfo> Nodes(LabData d) =>
        IsRoom ? d.Room(Name) : d.Node(Name) is { } n ? [n] : [];
}

public static class ProtoExtensions
{
    public static bool IsDone(this JobState s) => s is JobState.Succeeded or JobState.Failed;

    public static bool IsOff(this VmState s) => s is VmState.Off or VmState.Unspecified;

    /// <summary>Someone is logged in on an online node.</summary>
    public static bool InUse(this NodeInfo n) => n.Online && n.Facts is { Users.Count: > 0 };

    public static Facts FactsOrEmpty(this NodeInfo n) => n.Facts ?? new Facts();
}
