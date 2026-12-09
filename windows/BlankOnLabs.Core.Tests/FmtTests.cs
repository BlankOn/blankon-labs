using Blankonlabs.V1;

namespace BlankOnLabs.Core.Tests;

public class FmtTests
{
    private const long Now = 1_800_000_000;

    private static NodeInfo Node(string name, string room = "Lab 1", bool online = true, string[]? users = null, string image = "", string[]? images = null)
    {
        var f = new Facts { SystemImage = image };
        f.Users.AddRange(users ?? []);
        f.Images.AddRange(images ?? ["local-baseline"]);
        return new NodeInfo { Id = name, Name = name, Room = room, Online = online, LastSeen = Now - 300, Facts = f };
    }

    [Fact]
    public void Ago()
    {
        Assert.Equal("never", Fmt.Ago(0, Now));
        Assert.Equal("just now", Fmt.Ago(Now - 5, Now));
        Assert.Equal("just now", Fmt.Ago(Now + 50, Now));
        Assert.Equal("10 min ago", Fmt.Ago(Now - 600, Now));
        Assert.Equal("3 h ago", Fmt.Ago(Now - 3 * 3600 - 5, Now));
        Assert.Equal("yesterday", Fmt.Ago(Now - 86400 - 5, Now));
        Assert.Equal("3 days ago", Fmt.Ago(Now - 3 * 86400, Now));
    }

    [Fact]
    public void Pins() => Assert.Equal(("482 913", "12345"), (Fmt.Pin("482913"), Fmt.Pin("12345")));

    [Fact]
    public void JobTitlesAndActivity()
    {
        var reset = new Job { ResetSystem = new ResetSystem { Image = "local-baseline" } };
        var install = new Job { InstallImage = new InstallImage { Image = "image-1-v3" } };
        Assert.Equal("Reset to local-baseline", Fmt.JobTitle(reset));
        Assert.Equal("Reboot", Fmt.JobTitle(new Job { Reboot = new Reboot() }));
        Assert.Equal("Power off", Fmt.JobTitle(new Job { Poweroff = new Poweroff() }));
        Assert.Equal("Install image-1-v3", Fmt.JobTitle(install));
        Assert.Equal("Unknown job", Fmt.JobTitle(new Job()));
        Assert.Equal("Unknown job", Fmt.JobTitle(null));

        Assert.Equal("Resetting…", Fmt.JobActivity(reset, JobState.Running));
        Assert.Equal("Reset waiting", Fmt.JobActivity(reset, JobState.Queued));
        Assert.Equal("Receiving the new system…", Fmt.JobActivity(install, JobState.Dispatched));
        Assert.Equal("Working…", Fmt.JobActivity(null, JobState.Running));

        Assert.Equal("Receiving the new system… 45%", Fmt.NodeActivity(new JobInfo { Job = install, State = JobState.Running, Percent = 45 }));
        Assert.Equal("Receiving the new system…", Fmt.NodeActivity(new JobInfo { Job = install, State = JobState.Running, Percent = 100 }));
        Assert.Equal("Install waiting", Fmt.NodeActivity(new JobInfo { Job = install, State = JobState.Queued, Percent = 45 }));
    }

    [Fact]
    public void JobRows()
    {
        var j = new JobInfo { NodeName = "pc-01", Job = new Job { Reboot = new Reboot() }, State = JobState.Failed, UpdatedAt = Now - 120, Message = "agent gone" };
        Assert.Equal("pc-01 — Reboot", Fmt.JobRowTitle(j));
        Assert.Equal("Failed · 2 min ago · agent gone", Fmt.JobSubtitle(j, Now));
        j.Message = "";
        j.State = JobState.Queued;
        Assert.Equal("Waiting for the computer · 2 min ago", Fmt.JobSubtitle(j, Now));
    }

    [Fact]
    public void NodeSubtitles()
    {
        Assert.Equal("No one logged in", Fmt.NodeSubtitle(Node("a"), Now));
        Assert.Equal("In use by siti, ani", Fmt.NodeSubtitle(Node("a", users: ["siti", "ani"]), Now));
        Assert.Equal("Offline · last seen 5 min ago", Fmt.NodeSubtitle(Node("a", online: false, users: ["siti"]), Now));
        var details = Fmt.NodeDetails(Node("a"));
        Assert.Contains("Images: local-baseline", details);
        Assert.Contains("not adopted", details);
    }

    [Fact]
    public void RoomSummaries()
    {
        Assert.Equal("2 of 3 online · 1 in use · runs image-1-v3", Fmt.RoomSummary([
            Node("a", image: "image-1-v3", users: ["x"]), Node("b", image: "image-1-v3"), Node("c", online: false, image: "image-1-v3", users: ["y"])]));
        Assert.Equal("1 of 2 online · 1 run image-1-v2", Fmt.RoomSummary([Node("a", image: "image-1-v2"), Node("b", online: false)]));
        Assert.Equal("0 of 0 online", Fmt.RoomSummary([]));
    }

    [Fact]
    public void VmTexts()
    {
        var v = new VmInfo { Name = "image-1", State = VmState.Running, MemoryMb = 4096, Cpus = 2, DiskGb = 40, DiskUsedBytes = 6_100_000_000 };
        Assert.Equal("Running · 4 GB memory · 2 CPUs · 40 GB disk (6.1 GB used)", Fmt.VmSpecs(v));
        v.MemoryMb = 1500;
        v.Cpus = 1;
        v.State = VmState.Off;
        v.Busy = "Saving version 3";
        v.DiskUsedBytes = 12_400_000_000;
        Assert.Equal("Off · 1500 MB memory · 1 CPU · 40 GB disk (12 GB used) · Saving version 3", Fmt.VmSpecs(v));
        Assert.Equal("Shutting down…", Fmt.VmStateText(VmState.Stopping));
        Assert.Equal("debian.iso", Fmt.FileName("/home/budi/iso/debian.iso"));
        Assert.Equal("x.iso", Fmt.FileName("C:\\x.iso"));
        Assert.Equal("image-2", Fmt.SuggestVmName(["image-1", "image-3"]));
        var s = new SnapshotInfo { Label = "clean", Created = Now, SizeBytes = 3_200_000_000, Consistent = false };
        Assert.EndsWith(" · 3.2 GB · may miss the last seconds of changes", Fmt.SnapshotSubtitle(s));
        s.Consistent = true;
        Assert.EndsWith(" · 3.2 GB", Fmt.SnapshotSubtitle(s));
    }

    [Fact]
    public void WhenAndClockUseLocalTime()
    {
        var t = new DateTimeOffset(2026, 12, 6, 14, 20, 0, TimeZoneInfo.Local.GetUtcOffset(new DateTime(2026, 12, 6, 14, 20, 0))).ToUnixTimeSeconds();
        Assert.Equal("6 Dec, 14:20", Fmt.When(t));
        Assert.Equal("14:20", Fmt.Clock(t));
    }

    [Fact]
    public void DeployTexts()
    {
        var d = new DeployInfo { Vm = "image-1", Version = 3, State = DeployState.Saving, CreatedAt = Now, Message = "6 of 6 computers have it" };
        d.Rooms.AddRange(["Lab 1", "Lab 2"]);
        Assert.Equal("Saving image-1 as version 3", Fmt.DeployStateTitle(d));
        Assert.True(Fmt.DeployIsActive(d));
        Assert.StartsWith("Version 3 to Lab 1, Lab 2 · ", Fmt.DeploySummary(d));
        Assert.EndsWith(" · 6 of 6 computers have it", Fmt.DeploySummary(d));
        d.State = DeployState.Done;
        Assert.Equal("Version 3 is deployed", Fmt.DeployStateTitle(d));
        Assert.False(Fmt.DeployIsActive(d));
        Assert.Equal("Trying it on one computer", Fmt.DeployStateTitle(new DeployInfo { State = DeployState.Testing }));
        Assert.Equal("Deploy failed", Fmt.DeployStateTitle(new DeployInfo { State = DeployState.Failed }));

        Assert.Equal("Waiting for the computer to start", Fmt.DeployJobSubtitle(new JobInfo { State = JobState.Queued }));
        Assert.Equal("45%", Fmt.DeployJobSubtitle(new JobInfo { State = JobState.Running, Percent = 45 }));
        Assert.Equal("Receiving", Fmt.DeployJobSubtitle(new JobInfo { State = JobState.Running, Percent = 45, Message = "Receiving" }));
        Assert.Equal("1 computer · 0 online", Fmt.DeployRoomSubtitle([Node("a", online: false)]));
        Assert.Equal("2 computers · 2 online", Fmt.DeployRoomSubtitle([Node("a"), Node("b")]));
    }

    [Fact]
    public void LabDataLookupsAndShapes()
    {
        var running = new JobInfo { Id = 2, NodeId = "b", State = JobState.Running };
        var done = new JobInfo { Id = 1, NodeId = "a", State = JobState.Succeeded };
        var d = new LabData([Node("b", "Lab 2"), Node("a", "Lab 1"), Node("c", "Lab 10")], null, [running, done],
            [new VmInfo { Name = "image-1" }], [new DeployInfo { Id = 9, Vm = "image-1", State = DeployState.Sending }, new DeployInfo { Id = 8, Vm = "image-1" }]);
        Assert.Equal(["Lab 1", "Lab 10", "Lab 2"], d.Rooms());
        Assert.Same(running, d.ActiveJob("b"));
        Assert.Null(d.ActiveJob("a"));
        Assert.Equal(9, d.LatestDeploy("image-1")!.Id);
        Assert.Equal("Lab 2:b\nLab 1:a\nLab 10:c", d.ComputersShape());
        Assert.Contains("|9:True", d.VmsShape());
        Assert.Single(Scope.Room("Lab 1").Nodes(d));
        Assert.Empty(Scope.Node("zz").Nodes(d));
    }
}

public class TextsTests
{
    private static NodeInfo Node(string name, bool online = true, string[]? users = null, string[]? images = null)
    {
        var f = new Facts();
        f.Users.AddRange(users ?? []);
        f.Images.AddRange(images ?? ["local-baseline"]);
        return new NodeInfo { Name = name, Room = "Lab 1", Online = online, Facts = f };
    }

    [Fact]
    public void ScopeAndWarnings()
    {
        Assert.Equal("pc-01", Texts.ScopeText(Scope.Node("pc-01"), [Node("pc-01")]));
        Assert.Equal("the computer in Lab 1", Texts.ScopeText(Scope.Room("Lab 1"), [Node("a")]));
        Assert.Equal("all 2 computers in Lab 1", Texts.ScopeText(Scope.Room("Lab 1"), [Node("a"), Node("b")]));

        Assert.Equal("", Texts.InUseWarning([Node("a")]));
        Assert.Equal("\n\nsiti is logged in now and will lose unsaved work.", Texts.InUseWarning([Node("a", users: ["siti"])]));
        Assert.Equal("\n\n1 of them are in use now; unsaved work will be lost.", Texts.InUseWarning([Node("a", users: ["siti"]), Node("b")]));
        Assert.Equal("", Texts.InUseWarning([Node("a", online: false, users: ["siti"])]));

        Assert.Equal("\n\nIt’s offline now; this happens when it comes back.", Texts.OfflineNote([Node("a", online: false)]));
        Assert.Equal("\n\n1 of them is offline; it does this when it comes back.", Texts.OfflineNote([Node("a", online: false), Node("b")]));
        Assert.Equal("\n\n2 of them are offline; they do this when they come back.", Texts.OfflineNote([Node("a", online: false), Node("b", online: false)]));
    }

    [Fact]
    public void ResetQuestion()
    {
        var one = Texts.Reset(Scope.Node("pc-01"), [Node("pc-01", users: ["siti"])]);
        Assert.Equal("Reset pc-01?", one.Heading);
        Assert.Equal("Everything changed on it since the image was made is discarded, and it restarts. Home folders are kept.\n\nsiti is logged in now and will lose unsaved work.", one.Body);
        Assert.Equal("Reset", one.Button);
        var room = Texts.Reset(Scope.Room("Lab 1"), [Node("a"), Node("b")]);
        Assert.Equal("Everything changed on them since the image was made is discarded, and they restart. Home folders are kept.", room.Body);

        var (imgs, def) = Texts.ResetImages([Node("a", images: ["local-baseline", "image-1-v3"]), Node("b", images: ["image-1-v3", "local-baseline"])]);
        Assert.Equal(["local-baseline", "image-1-v3"], imgs);
        Assert.Equal(0, def);
        (imgs, def) = Texts.ResetImages([Node("a", images: ["x", "y"]), Node("b", images: ["z"])]);
        Assert.Equal(["local-baseline"], imgs);
        Assert.Equal(0, def);
        (imgs, def) = Texts.ResetImages([Node("a", images: ["image-1-v3", "local-baseline"])]);
        Assert.Equal(1, def);
    }

    [Fact]
    public void PowerQuestions()
    {
        Assert.Null(Texts.PowerConfirm(Scope.Node("pc-01"), [Node("pc-01")], Texts.Power.Reboot));
        var busy = Texts.PowerConfirm(Scope.Node("pc-01"), [Node("pc-01", users: ["siti"])], Texts.Power.Reboot)!;
        Assert.Equal("Reboot pc-01?", busy.Heading);
        Assert.StartsWith("It restarts now.", busy.Body);
        var room = Texts.PowerConfirm(Scope.Room("Lab 1"), [Node("a"), Node("b", online: false)], Texts.Power.Reboot)!;
        Assert.Equal("They restart now.\n\n1 of them is offline; it does this when it comes back.", room.Body);
        var off = Texts.PowerConfirm(Scope.Node("pc-01"), [Node("pc-01")], Texts.Power.Off)!;
        Assert.Equal(("Power off pc-01?", "Someone has to switch it on again by hand.", "Power Off"), (off.Heading, off.Body, off.Button));
        Assert.Equal(Job.KindOneofCase.Poweroff, Texts.PowerJob(Texts.Power.Off).KindCase);
    }

    [Fact]
    public void SubmittedMessages()
    {
        JobInfo J(JobState s) => new() { State = s };
        Assert.Equal("Sent “reboot” to pc-01", Texts.Submitted(Scope.Node("pc-01"), [J(JobState.Dispatched)], "reboot"));
        Assert.Equal("pc-01 is offline; it will reboot when it’s back", Texts.Submitted(Scope.Node("pc-01"), [J(JobState.Queued)], "reboot"));
        Assert.Equal("Sent “reset” to 3 computers; 1 is offline and gets it when it’s back",
            Texts.Submitted(Scope.Room("Lab 1"), [J(JobState.Queued), J(JobState.Dispatched), J(JobState.Dispatched)], "reset"));
        Assert.Equal("Sent “reset” to 2 computers; 2 are offline and get it when they’re back",
            Texts.Submitted(Scope.Room("Lab 1"), [J(JobState.Queued), J(JobState.Queued)], "reset"));
        Assert.Equal("1 computer is offline; it will power off when it’s back", Texts.Submitted(Scope.Room("Lab 1"), [J(JobState.Queued)], "power off"));
    }

    [Fact]
    public void PinTexts()
    {
        var p = new PinInfo { Pin = "482913", Room = "Lab 1", Added = 2, ExpiresAt = 1_800_000_000 };
        Assert.Equal("Adding computers to Lab 1 — PIN 482 913", Texts.PinBanner(p));
        Assert.Equal("sudo blankonlabs-agent enroll --pin 482913", Texts.EnrollCommand(p));
        Assert.StartsWith("2 computers added · The PIN works until ", Texts.PinStatus(p));
        p.Added = 0;
        Assert.StartsWith("No computers added yet · ", Texts.PinStatus(p));
        p.Added = 1;
        Assert.StartsWith("1 computer added · ", Texts.PinStatus(p));
        Assert.Equal("Lab 3", Texts.DefaultRoom("Lab 3", LabData.Empty));
        Assert.Equal("Lab 1", Texts.DefaultRoom(null, LabData.Empty));
    }

    [Fact]
    public void VmQuestions()
    {
        Assert.Equal("Its disk and its 2 snapshots are deleted. This can’t be undone.", Texts.DeleteVm("image-1", 2).Body);
        Assert.Equal("Its disk is deleted. This can’t be undone.", Texts.DeleteVm("image-1", 0).Body);
        Assert.EndsWith("\n\nimage-1 is running: it is forced off first.", Texts.RestoreSnapshot("image-1", "clean", true).Body);
        Assert.Equal("Restore image-1?", Texts.RestoreSnapshot("image-1", "clean", false).Heading);
        Assert.Contains("qemu-guest-agent", Texts.SnapshotBody(new VmInfo { State = VmState.Running }));
        Assert.DoesNotContain("qemu-guest-agent", Texts.SnapshotBody(new VmInfo { State = VmState.Running, GuestAgent = true }));
        Assert.DoesNotContain("qemu-guest-agent", Texts.SnapshotBody(new VmInfo { State = VmState.Off }));
        Assert.Equal("Force image-1 Off?", Texts.ForceOff("image-1").Heading);
    }

    [Fact]
    public void ExplainsDeployFailures()
    {
        Assert.Equal(("Couldn’t deploy", "disk full"), Texts.ExplainDeployFailure("v", "disk full (Internal)"));
        Assert.Equal(("Couldn’t deploy", "keep (this part)"), Texts.ExplainDeployFailure("v", "keep (this part)"));
        Assert.Equal("No computers to deploy to", Texts.ExplainDeployFailure("v", "There are no computers in Lab 9").Title);
        Assert.Equal("This VM can’t be deployed as it is", Texts.ExplainDeployFailure("v", "/boot is not on btrfs").Title);
    }
}
