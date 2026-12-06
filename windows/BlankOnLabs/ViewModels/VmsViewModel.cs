using System.Collections.ObjectModel;
using System.Windows.Input;
using Blankonlabs.V1;
using BlankOnLabs.Core;
using CommunityToolkit.Mvvm.ComponentModel;
using CommunityToolkit.Mvvm.Input;
using VmAction = Blankonlabs.V1.VmActionRequest.Types.Action;

namespace BlankOnLabs.ViewModels;

public sealed class SnapshotRowViewModel(VmsViewModel page, string vm, SnapshotInfo s)
{
    public string Label { get; } = s.Label;
    public string Subtitle { get; } = Fmt.SnapshotSubtitle(s);
    public ICommand RestoreCommand { get; } = new AsyncRelayCommand(() => page.RestoreSnapshotAsync(vm, s.Id));
    public ICommand DeleteCommand { get; } = new AsyncRelayCommand(() => page.DeleteSnapshotAsync(vm, s.Id));
}

/// <summary>The latest deploy of a VM; updated in place as progress comes in.</summary>
public sealed class DeployRowViewModel : ObservableObject
{
    public DeployRowViewModel(VmsViewModel page, long id)
    {
        Id = id;
        ShowCommand = new RelayCommand(() => page.ShowDeploy(Id));
    }

    public long Id { get; }
    public ICommand ShowCommand { get; }

    private string _title = "";
    public string Title { get => _title; private set => SetProperty(ref _title, value); }

    private string _summary = "";
    public string Summary { get => _summary; private set => SetProperty(ref _summary, value); }

    private double _progress;
    public double Progress { get => _progress; private set => SetProperty(ref _progress, value); }

    private bool _active;
    public bool Active { get => _active; private set => SetProperty(ref _active, value); }

    public void Update(DeployInfo d)
    {
        Title = Fmt.DeployStateTitle(d);
        Summary = Fmt.DeploySummary(d);
        Progress = Math.Min(d.Percent, 100u);
        Active = Fmt.DeployIsActive(d);
    }
}

/// <summary>A VM's card.</summary>
public sealed class VmCardViewModel
{
    public VmCardViewModel(VmsViewModel page, VmInfo v, DeployInfo? deploy)
    {
        Name = v.Name;
        Specs = Fmt.VmSpecs(v);
        var off = v.State.IsOff();
        IsOff = off;
        IsTransitioning = v.State is VmState.Starting or VmState.Stopping;
        IsOn = v.State is VmState.Running or VmState.Paused;
        CanDeploy = string.IsNullOrEmpty(v.Busy);
        HasIso = !string.IsNullOrEmpty(v.Iso);
        IsoFile = HasIso ? Fmt.FileName(v.Iso) : "";
        IsoPath = v.Iso;
        Snapshots = v.Snapshots.Reverse().Select(s => new SnapshotRowViewModel(page, v.Name, s)).ToList();
        if (deploy is not null)
        {
            Deploy = new DeployRowViewModel(page, deploy.Id);
            Deploy.Update(deploy);
        }
        DeployCommand = new AsyncRelayCommand(() => page.DeployAsync(Name));
        StartCommand = new AsyncRelayCommand(() => page.ActionAsync(Name, VmAction.Start, "Couldn’t start"));
        OpenScreenCommand = new RelayCommand(() => page.OpenScreen(Name));
        ShutdownCommand = new AsyncRelayCommand(() => page.ActionAsync(Name, VmAction.Shutdown, "Couldn’t shut down"));
        ForceOffCommand = new AsyncRelayCommand(() => page.ForceOffAsync(Name));
        InsertIsoCommand = new AsyncRelayCommand(() => page.InsertIsoAsync(Name));
        EjectCommand = new AsyncRelayCommand(() => page.SetIsoAsync(Name, ""));
        DeleteCommand = new AsyncRelayCommand(() => page.DeleteVmAsync(Name));
        TakeSnapshotCommand = new AsyncRelayCommand(() => page.TakeSnapshotAsync(Name, null));
    }

    public string Name { get; }
    public string Specs { get; }
    public bool IsOff { get; }
    public bool IsOn { get; }
    public bool IsTransitioning { get; }
    /// <summary>Shut Down / Force Off are offered only while it isn't off.</summary>
    public bool ShowPower => !IsOff;
    public bool CanDeploy { get; }
    public bool HasIso { get; }
    public string IsoFile { get; }
    public string IsoPath { get; }
    public IReadOnlyList<SnapshotRowViewModel> Snapshots { get; }
    public DeployRowViewModel? Deploy { get; }
    public bool HasDeploy => Deploy is not null;

    public ICommand DeployCommand { get; }
    public ICommand StartCommand { get; }
    public ICommand OpenScreenCommand { get; }
    public ICommand ShutdownCommand { get; }
    public ICommand ForceOffCommand { get; }
    public ICommand InsertIsoCommand { get; }
    public ICommand EjectCommand { get; }
    public ICommand DeleteCommand { get; }
    public ICommand TakeSnapshotCommand { get; }
}

/// <summary>The Virtual Machines page and its actions (crates/gui/src/vms.rs, deploy.rs).</summary>
public sealed class VmsViewModel : ObservableObject
{
    private readonly MainViewModel _main;
    private string? _shape;

    public VmsViewModel(MainViewModel main)
    {
        _main = main;
        NewVmCommand = new AsyncRelayCommand(NewVmAsync);
    }

    public MainViewModel Main => _main;

    public ObservableCollection<VmCardViewModel> Vms { get; } = [];

    private bool _isEmpty = true;
    public bool IsEmpty { get => _isEmpty; private set => SetProperty(ref _isEmpty, value); }

    public ICommand NewVmCommand { get; }

    /// <summary>Open screen windows, one per VM.</summary>
    private readonly Dictionary<string, Display.ScreenWindow> _screens = [];

    public void Update(LabData d)
    {
        var shape = d.VmsShape();
        if (shape != _shape)
        {
            _shape = shape;
            Vms.Clear();
            foreach (var v in d.Vms)
            {
                Vms.Add(new VmCardViewModel(this, v, d.LatestDeploy(v.Name)));
            }
        }
        else
        {
            foreach (var card in Vms)
            {
                if (card.Deploy is { } row && d.Deploy(row.Id) is { } dep)
                {
                    row.Update(dep);
                }
            }
        }
        IsEmpty = d.Vms.Count == 0;
    }

    private IUi Ui => _main.Ui;

    // ------------------------------------------------------------ actions

    public async Task ActionAsync(string name, VmAction a, string what)
    {
        if (await _main.Call(what, c => c.VmActionAsync(name, a)))
        {
            await _main.ReloadAsync();
        }
    }

    public async Task ForceOffAsync(string name, IUi? ui = null)
    {
        if (await (ui ?? Ui).Dialogs.ConfirmAsync(Texts.ForceOff(name)))
        {
            await ActionAsync(name, VmAction.ForceOff, "Couldn’t force off");
        }
    }

    public async Task DeleteVmAsync(string name)
    {
        var snaps = _main.Data.Vm(name)?.Snapshots.Count ?? 0;
        if (!await Ui.Dialogs.ConfirmAsync(Texts.DeleteVm(name, snaps)))
        {
            return;
        }
        if (await _main.Call("Couldn’t delete", c => c.VmActionAsync(name, VmAction.Delete)))
        {
            Ui.Toast($"Deleted {name}");
            await _main.ReloadAsync();
        }
    }

    private string SnapshotLabel(string vm, string id) =>
        _main.Data.Vm(vm)?.Snapshots.FirstOrDefault(s => s.Id == id)?.Label ?? "this snapshot";

    public async Task RestoreSnapshotAsync(string vm, string id)
    {
        var label = SnapshotLabel(vm, id);
        var running = _main.Data.Vm(vm) is { } v && !v.State.IsOff();
        if (!await Ui.Dialogs.ConfirmAsync(Texts.RestoreSnapshot(vm, label, running)))
        {
            return;
        }
        var ok = await _main.Call("Couldn’t restore", async c =>
        {
            if (running)
            {
                await c.VmActionAsync(vm, VmAction.ForceOff);
            }
            await c.RestoreSnapshotAsync(vm, id);
        });
        if (ok)
        {
            Ui.Toast(Texts.Restored(vm, label));
            await _main.ReloadAsync();
        }
    }

    public async Task DeleteSnapshotAsync(string vm, string id)
    {
        if (await Ui.Dialogs.ConfirmAsync(Texts.DeleteSnapshot(SnapshotLabel(vm, id))) &&
            await _main.Call("Couldn’t delete the snapshot", c => c.DeleteSnapshotAsync(vm, id)))
        {
            await _main.ReloadAsync();
        }
    }

    /// <summary>Asks for a name and takes a snapshot; the dialog shows over <paramref name="ui"/> (the screen window) if given.</summary>
    public async Task TakeSnapshotAsync(string vm, IUi? ui)
    {
        ui ??= Ui;
        var label = await ui.Dialogs.PromptAsync(Texts.SnapshotHeading(vm), Texts.SnapshotBody(_main.Data.Vm(vm)), "Name", "", "Take Snapshot");
        if (label is null)
        {
            return;
        }
        ui.Toast($"Taking a snapshot of {vm}…");
        var c = _main.ClientOrComplain("Couldn’t take a snapshot");
        if (c is null)
        {
            return;
        }
        try
        {
            var s = await c.TakeSnapshotAsync(vm, label);
            ui.Toast($"Snapshot “{s.Label}” saved");
            await _main.ReloadAsync();
        }
        catch (MasterException e)
        {
            ui.Error("Couldn’t take a snapshot", e);
        }
    }

    public async Task InsertIsoAsync(string vm)
    {
        var current = _main.Data.Vm(vm)?.Iso ?? "";
        var path = await Ui.Dialogs.PromptAsync("Insert Installer ISO", "The ISO file must be on the master. It is used at the next start.",
            Texts.PathOnMasterHint, current, "Insert");
        if (path is not null)
        {
            await SetIsoAsync(vm, path);
        }
    }

    public async Task SetIsoAsync(string vm, string iso)
    {
        if (await _main.Call("Couldn’t change the ISO", c => c.SetVmIsoAsync(vm, iso)))
        {
            Ui.Toast(Texts.IsoChanged(iso.Length == 0));
            await _main.ReloadAsync();
        }
    }

    public async Task NewVmAsync()
    {
        var created = await Dialogs.NewVmDialog.ShowAsync(_main);
        if (created is not null)
        {
            Ui.Toast($"Created {created.Name}");
            await _main.ReloadAsync();
        }
    }

    public Task DeployAsync(string vm) => Dialogs.DeployDialog.ShowAsync(_main, vm);

    public void ShowDeploy(long id) => _ = Dialogs.DeployProgressDialog.ShowAsync(_main, id);

    public void OpenScreen(string vm)
    {
        if (_screens.TryGetValue(vm, out var w))
        {
            w.Activate();
            return;
        }
        var window = new Display.ScreenWindow(_main, vm) { Owner = null };
        _screens[vm] = window;
        window.Closed += (_, _) => _screens.Remove(vm);
        window.Show();
    }
}
