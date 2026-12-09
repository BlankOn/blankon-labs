using Blankonlabs.V1;

namespace BlankOnLabs.Core;

/// <summary>A question before doing something: heading, body and the button that does it.</summary>
public sealed record Confirm(string Heading, string Body, string Button, bool Destructive = true);

/// <summary>
/// The texts of the app's dialogs and notifications, word for word as in
/// the GTK app (crates/gui/src/actions.rs, vms.rs, deploy.rs), so both apps
/// say the same thing to teachers.
/// </summary>
public static class Texts
{
    public const string AppName = "BlankOn Labs";
    public const string AboutComments = "Manage the computers in your school’s labs.";

    // -------------------------------------------------------- connecting

    public const string ConnectTitle = "Connect to Your Lab";
    public const string ConnectBody =
        "To manage your lab from this computer, you need a connection file from your lab admin. " +
        "They make it on the master with";
    public const string ConnectCommand = "blankonlabs-ctl teacher add <your name> --out <file>.blankonlabs";
    public const string ConnectAfter = "and give you the file (e.g. on a USB stick). Import it here; it is kept for your Windows account only.";
    public const string ImportButton = "Import Connection File…";
    public const string Connecting = "Connecting to the Master…";
    public const string Offline = "Can’t Reach the Master";
    public const string RetryNote = "Trying again every few seconds.";

    // ---------------------------------------------------- adding computers

    public const string AddIntro =
        "You get a PIN to type on each computer. They find this computer on the network by themselves " +
        "and join the room right away. The computers need Debian with blankonlabs-agent, adopted into the lab layout.";

    /// <summary>The room to offer: the last one used, else the first one, else "Lab 1".</summary>
    public static string DefaultRoom(string? lastRoom, LabData d) =>
        !string.IsNullOrEmpty(lastRoom) ? lastRoom : d.Rooms().FirstOrDefault() ?? "Lab 1";

    public static string PinBanner(PinInfo p) => $"Adding computers to {p.Room} — PIN {Fmt.Pin(p.Pin)}";
    public static string PinLead(PinInfo p) => $"To add a computer to {p.Room}, run this on it:";
    public static string EnrollCommand(PinInfo p) => $"sudo blankonlabs-agent enroll --pin {p.Pin}";

    public static string PinStatus(PinInfo p)
    {
        var added = p.Added switch
        {
            0 => "No computers added yet",
            1 => "1 computer added",
            var n => $"{n} computers added",
        };
        return $"{added} · The PIN works until {Fmt.Clock(p.ExpiresAt)}";
    }

    // ------------------------------------------------------------- jobs

    /// <summary>"pc-01", or "all 12 computers in Lab 1".</summary>
    public static string ScopeText(Scope scope, IReadOnlyList<NodeInfo> nodes) => scope switch
    {
        { IsRoom: false } => scope.Name,
        _ when nodes.Count == 1 => $"the computer in {scope.Name}",
        _ => $"all {nodes.Count} computers in {scope.Name}",
    };

    /// <summary>"Someone is using it" style warning, or "".</summary>
    public static string InUseWarning(IReadOnlyList<NodeInfo> nodes)
    {
        var busy = nodes.Where(n => n.InUse()).ToList();
        return busy.Count switch
        {
            0 => "",
            1 when nodes.Count == 1 => $"\n\n{string.Join(", ", busy[0].FactsOrEmpty().Users)} is logged in now and will lose unsaved work.",
            _ => $"\n\n{busy.Count} of them are in use now; unsaved work will be lost.",
        };
    }

    public static string OfflineNote(IReadOnlyList<NodeInfo> nodes)
    {
        var n = nodes.Count(x => !x.Online);
        return n switch
        {
            0 => "",
            1 when nodes.Count == 1 => "\n\nIt’s offline now; this happens when it comes back.",
            1 => "\n\n1 of them is offline; it does this when it comes back.",
            _ => $"\n\n{n} of them are offline; they do this when they come back.",
        };
    }

    /// <summary>The notification after sending a job: "Sent “reset” to 12 computers; 1 is offline and gets it when it’s back".</summary>
    public static string Submitted(Scope scope, IReadOnlyList<JobInfo> jobs, string verb)
    {
        var queued = jobs.Count(j => j.State == JobState.Queued);
        var who = scope.IsRoom ? (jobs.Count == 1 ? "1 computer" : $"{jobs.Count} computers") : scope.Name;
        var msg = $"Sent “{verb}” to {who}";
        if (queued == 1 && jobs.Count > 1)
        {
            msg += "; 1 is offline and gets it when it’s back";
        }
        else if (queued > 1 && jobs.Count > 1)
        {
            msg += $"; {queued} are offline and get it when they’re back";
        }
        else if (queued > 0)
        {
            msg = $"{who} is offline; it will {verb} when it’s back";
        }
        return msg;
    }

    /// <summary>Images every target has (the choice for Reset), and which to preselect.</summary>
    public static (IReadOnlyList<string> Images, int Default) ResetImages(IReadOnlyList<NodeInfo> nodes)
    {
        if (nodes.Count == 0)
        {
            return (["local-baseline"], 0);
        }
        var images = nodes[0].FactsOrEmpty().Images.ToList();
        foreach (var n in nodes.Skip(1))
        {
            var theirs = n.FactsOrEmpty().Images;
            images.RemoveAll(i => !theirs.Contains(i));
        }
        if (images.Count == 0)
        {
            images.Add("local-baseline");
        }
        var d = images.IndexOf("local-baseline");
        return (images, d < 0 ? 0 : d);
    }

    public static Confirm Reset(Scope scope, IReadOnlyList<NodeInfo> nodes)
    {
        var one = nodes.Count == 1;
        var body =
            $"Everything changed on {(one ? "it" : "them")} since the image was made is discarded, and {(one ? "it" : "they")} restart{(one ? "s" : "")}. Home folders are kept." +
            InUseWarning(nodes) + OfflineNote(nodes);
        return new Confirm($"Reset {ScopeText(scope, nodes)}?", body, "Reset");
    }

    public enum Power
    {
        Reboot,
        Off,
    }

    public static string PowerVerb(Power p) => p == Power.Reboot ? "reboot" : "power off";

    public static Job PowerJob(Power p) => p == Power.Reboot ? new Job { Reboot = new Reboot() } : new Job { Poweroff = new Poweroff() };

    /// <summary>The question before a reboot or power off; null when none is needed (rebooting one unused computer).</summary>
    public static Confirm? PowerConfirm(Scope scope, IReadOnlyList<NodeInfo> nodes, Power p)
    {
        var warning = InUseWarning(nodes);
        if (p == Power.Reboot && warning.Length == 0 && !scope.IsRoom)
        {
            return null;
        }
        var who = ScopeText(scope, nodes);
        var (heading, body, button) = p switch
        {
            Power.Reboot => ($"Reboot {who}?", $"They restart now.{warning}{OfflineNote(nodes)}", "Reboot"),
            _ => ($"Power off {who}?", $"Someone has to switch {(nodes.Count == 1 ? "it" : "them")} on again by hand.{warning}", "Power Off"),
        };
        if (nodes.Count == 1)
        {
            body = body.Replace("They restart", "It restarts", StringComparison.Ordinal);
        }
        return new Confirm(heading, body, button);
    }

    public static Confirm RemoveNode(string name) => new(
        $"Remove {name}?",
        "It can no longer connect, and its job history is deleted. To manage it again, add it again with a PIN; on the computer, add --force to the enroll command.",
        "Remove");

    public static string EditHeading(string name) => $"Edit {name}";
    public static string Edited(string old, NodeInfo n) => $"{old} is now {n.Name} in {n.Room}";

    public static Confirm GoBack(string room) => new(
        $"Go Back in {room}?",
        $"Every computer in {room} goes back to the version it ran before the last deploy, and restarts. " +
        "Files in home folders stay; other changes on the computers are lost.",
        "Go Back");

    public static string WentBack(string room, int jobs) => $"{room}: going back on {jobs} computers";

    // -------------------------------------------------------------- VMs

    public const string NoVmsTitle = "No Virtual Machines";
    public const string NoVmsBody =
        "Prepare a lab computer by hand in a virtual machine: install software, set up the desktop, " +
        "and take snapshots to undo mistakes.";
    public const string NoComputersTitle = "No Computers Yet";
    public const string NoComputersBody = "Lab computers you add show up here, grouped by room.";
    public const string NoJobsTitle = "No Jobs Yet";
    public const string NoJobsBody = "Resets, reboots and other actions you send to computers show up here.";
    public const string JobsTitle = "Recent Jobs";
    public const string JobsDescription = "Jobs for an offline computer wait until it comes back.";
    public const string DeployTooltip = "Save this VM as a new version and install it on a room’s computers";
    public const string PathOnMasterHint = "Path on the master, e.g. /home/…/debian.iso";
    public const string ImportingDisk = "Copying the disk image; this can take a few minutes…";

    public static Confirm ForceOff(string name) => new(
        $"Force {name} Off?",
        "Like pulling the plug: unsaved work in the virtual machine is lost, and its disk may need checking at the next start.",
        "Force Off");

    public static Confirm DeleteVm(string name, int snapshots) => new(
        $"Delete {name}?",
        snapshots switch
        {
            0 => "Its disk is deleted. This can’t be undone.",
            1 => "Its disk and its snapshot are deleted. This can’t be undone.",
            var n => $"Its disk and its {n} snapshots are deleted. This can’t be undone.",
        },
        "Delete");

    public static Confirm RestoreSnapshot(string vm, string label, bool running)
    {
        var body = $"The disk goes back to how it was at “{label}”. Changes made since then are lost.";
        if (running)
        {
            body += $"\n\n{vm} is running: it is forced off first.";
        }
        return new Confirm($"Restore {vm}?", body, "Restore");
    }

    public static string Restored(string vm, string label) => $"{vm} is back at “{label}”";

    public static Confirm DeleteSnapshot(string label) => new(
        $"Delete “{label}”?",
        "The virtual machine can no longer go back to this snapshot.",
        "Delete");

    public static string SnapshotHeading(string vm) => $"Snapshot of {vm}";

    public static string SnapshotBody(VmInfo? v)
    {
        const string basic = "Saves the disk as it is now, so you can go back to it. A running VM pauses for a moment.";
        return v is not null && !v.State.IsOff() && !v.GuestAgent
            ? basic + "\n\nFiles saved in the last seconds may be missing: install qemu-guest-agent in the VM so it can flush its disks first, or shut it down."
            : basic;
    }

    public static string IsoChanged(bool ejecting) =>
        ejecting ? "ISO ejected; takes effect at the next start" : "ISO inserted; used at the next start";

    // ------------------------------------------------------------- deploy

    public static string DeployIntro(string vm) =>
        $"Saves {vm} as a new version and installs it on every computer in the rooms you choose. " +
        $"Programs and settings come from {vm}; files in home folders stay. Computers that are off get it when they start.";

    public const string SwitchNow = "Now (they restart)";
    public const string SwitchNextRestart = "At their next restart";
    public const string SwitchNowWarning = "Students lose unsaved work when their computer restarts.";
    public const string TestFirstTitle = "Try on one computer first";
    public const string TestFirstSubtitle = "It restarts with the new version; the others get it once it is back";
    public const string DeployCanClose = "You can close this window: the deploy carries on.";

    public static string DeployRunningNote(string vm) => $"{vm} is running. It shuts down first.";

    /// <summary>A heading and a full explanation for a failed deploy.</summary>
    public static (string Title, string Text) ExplainDeployFailure(string vm, string message)
    {
        var msg = message;
        // gRPC errors may read "message (Code)"; people need only the message.
        var i = msg.LastIndexOf(" (", StringComparison.Ordinal);
        if (i >= 0 && msg.EndsWith(')') && !msg[(i + 2)..^1].Contains(' '))
        {
            msg = msg[..i];
        }
        var title =
            msg.Contains("is older than this program", StringComparison.Ordinal) ? "The master needs updating" :
            msg.Contains("btrfs", StringComparison.Ordinal) || msg.Contains("/boot", StringComparison.Ordinal) ? "This VM can’t be deployed as it is" :
            msg.Contains("shut down", StringComparison.Ordinal) ? $"{vm} is still running" :
            msg.Contains("There are no computers", StringComparison.Ordinal) ? "No computers to deploy to" :
            "Couldn’t deploy";
        return (title, msg);
    }
}
