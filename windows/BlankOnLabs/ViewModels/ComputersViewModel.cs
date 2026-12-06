using System.Collections.ObjectModel;
using System.Windows.Input;
using Blankonlabs.V1;
using BlankOnLabs.Core;
using CommunityToolkit.Mvvm.ComponentModel;
using CommunityToolkit.Mvvm.Input;

namespace BlankOnLabs.ViewModels;

/// <summary>One computer's row; updated in place so open menus stay open.</summary>
public sealed class NodeRowViewModel : ObservableObject
{
    public NodeRowViewModel(ComputersViewModel page, string name)
    {
        Name = name;
        EditCommand = new AsyncRelayCommand(() => page.EditAsync(Name));
        ResetCommand = new AsyncRelayCommand(() => page.ResetAsync(Scope.Node(Name)));
        RebootCommand = new AsyncRelayCommand(() => page.PowerAsync(Scope.Node(Name), Texts.Power.Reboot));
        PowerOffCommand = new AsyncRelayCommand(() => page.PowerAsync(Scope.Node(Name), Texts.Power.Off));
        RemoveCommand = new AsyncRelayCommand(() => page.RemoveAsync(Name));
    }

    public string Name { get; }

    private bool _online;
    public bool Online { get => _online; set => SetProperty(ref _online, value); }

    private string _subtitle = "";
    public string Subtitle { get => _subtitle; set => SetProperty(ref _subtitle, value); }

    private string _details = "";
    /// <summary>Host name, system, kernel, images, network: the tooltip.</summary>
    public string Details { get => _details; set => SetProperty(ref _details, value); }

    private string _activity = "";
    /// <summary>"Receiving the new system… 45%", or empty.</summary>
    public string Activity { get => _activity; set => SetProperty(ref _activity, value); }

    public string DotTooltip => Online ? "Online" : "Offline";
    public string MenuTooltip => $"Actions for {Name}";

    public ICommand EditCommand { get; }
    public ICommand ResetCommand { get; }
    public ICommand RebootCommand { get; }
    public ICommand PowerOffCommand { get; }
    public ICommand RemoveCommand { get; }

    public void Update(NodeInfo n, JobInfo? active)
    {
        Online = n.Online;
        OnPropertyChanged(nameof(DotTooltip));
        Subtitle = Fmt.NodeSubtitle(n);
        Details = Fmt.NodeDetails(n);
        Activity = active is null ? "" : Fmt.NodeActivity(active);
    }
}

/// <summary>A room: its heading and its computers.</summary>
public sealed class RoomViewModel : ObservableObject
{
    public RoomViewModel(ComputersViewModel page, string name)
    {
        Name = name;
        ResetAllCommand = new AsyncRelayCommand(() => page.ResetAsync(Scope.Room(Name)));
        RebootAllCommand = new AsyncRelayCommand(() => page.PowerAsync(Scope.Room(Name), Texts.Power.Reboot));
        PowerOffAllCommand = new AsyncRelayCommand(() => page.PowerAsync(Scope.Room(Name), Texts.Power.Off));
        GoBackCommand = new AsyncRelayCommand(() => page.GoBackAsync(Name));
    }

    public string Name { get; }
    public ObservableCollection<NodeRowViewModel> Nodes { get; } = [];

    private string _summary = "";
    /// <summary>"10 of 12 online · 3 in use · runs image-1-v3".</summary>
    public string Summary { get => _summary; set => SetProperty(ref _summary, value); }

    public string MenuTooltip => $"Actions for all computers in {Name}";

    public ICommand ResetAllCommand { get; }
    public ICommand RebootAllCommand { get; }
    public ICommand PowerOffAllCommand { get; }
    public ICommand GoBackCommand { get; }
}

/// <summary>The Computers page and its actions (crates/gui/src/actions.rs).</summary>
public sealed class ComputersViewModel : ObservableObject
{
    private readonly MainViewModel _main;
    private string? _shape;
    private readonly Dictionary<string, NodeRowViewModel> _rows = [];

    public ComputersViewModel(MainViewModel main)
    {
        _main = main;
        AddComputersCommand = new AsyncRelayCommand(AddComputersAsync);
    }

    public ObservableCollection<RoomViewModel> Rooms { get; } = [];

    private bool _isEmpty;
    public bool IsEmpty { get => _isEmpty; private set => SetProperty(ref _isEmpty, value); }

    private string _pinBanner = "";
    /// <summary>"Adding computers to Lab 1 — PIN 482 913" while a PIN runs; else empty.</summary>
    public string PinBanner { get => _pinBanner; private set => SetProperty(ref _pinBanner, value); }

    private bool _hasPin;
    public bool HasPin { get => _hasPin; private set => SetProperty(ref _hasPin, value); }

    public ICommand AddComputersCommand { get; }

    public void Update(LabData d)
    {
        HasPin = d.Pin is not null;
        PinBanner = d.Pin is { } p ? Texts.PinBanner(p) : "";

        var shape = d.ComputersShape();
        if (shape != _shape)
        {
            _shape = shape;
            Rooms.Clear();
            _rows.Clear();
            foreach (var room in d.Rooms())
            {
                var r = new RoomViewModel(this, room);
                foreach (var n in d.Room(room))
                {
                    var row = new NodeRowViewModel(this, n.Name);
                    r.Nodes.Add(row);
                    _rows[n.Name] = row;
                }
                Rooms.Add(r);
            }
        }
        IsEmpty = d.Nodes.Count == 0;
        foreach (var n in d.Nodes)
        {
            if (_rows.TryGetValue(n.Name, out var row))
            {
                row.Update(n, d.ActiveJob(n.Id));
            }
        }
        foreach (var r in Rooms)
        {
            r.Summary = Fmt.RoomSummary(d.Room(r.Name));
        }
    }

    // ------------------------------------------------------------ actions

    public Task AddComputersAsync() => Dialogs.AddComputersDialog.ShowAsync(_main);

    public async Task EditAsync(string name)
    {
        if (_main.Data.Node(name) is not { } n)
        {
            return;
        }
        var result = await _main.Ui.Dialogs.EditNodeAsync(name, n.Room, async (newName, room) =>
        {
            var c = _main.Client ?? throw new MasterException("Not connected to the master.");
            var node = await c.UpdateNodeAsync(name, newName, room);
            _main.Ui.Toast(Texts.Edited(name, node));
        });
        if (result)
        {
            await _main.ReloadAsync();
        }
    }

    private async Task Submit(Scope scope, Job job, string verb)
    {
        var (ok, jobs) = await _main.Call($"Couldn’t {verb}", c => c.SubmitAsync(scope, job));
        if (ok && jobs is not null)
        {
            _main.Ui.Toast(Texts.Submitted(scope, jobs, verb));
            await _main.ReloadAsync();
        }
    }

    public async Task ResetAsync(Scope scope)
    {
        var nodes = scope.Nodes(_main.Data);
        if (nodes.Count == 0)
        {
            return;
        }
        var (images, def) = Texts.ResetImages(nodes);
        var image = await _main.Ui.Dialogs.ResetAsync(Texts.Reset(scope, nodes), images, def);
        if (image is not null)
        {
            await Submit(scope, new Job { ResetSystem = new ResetSystem { Image = image } }, "reset");
        }
    }

    public async Task PowerAsync(Scope scope, Texts.Power p)
    {
        var nodes = scope.Nodes(_main.Data);
        if (nodes.Count == 0)
        {
            return;
        }
        // A reboot of an unused computer needs no question.
        if (Texts.PowerConfirm(scope, nodes, p) is { } q && !await _main.Ui.Dialogs.ConfirmAsync(q))
        {
            return;
        }
        await Submit(scope, Texts.PowerJob(p), Texts.PowerVerb(p));
    }

    public async Task RemoveAsync(string name)
    {
        if (!await _main.Ui.Dialogs.ConfirmAsync(Texts.RemoveNode(name)))
        {
            return;
        }
        if (await _main.Call("Couldn’t remove", c => c.RemoveNodeAsync(name)))
        {
            _main.Ui.Toast($"Removed {name}");
            await _main.ReloadAsync();
        }
    }

    public async Task GoBackAsync(string room)
    {
        if (!await _main.Ui.Dialogs.ConfirmAsync(Texts.GoBack(room)))
        {
            return;
        }
        var (ok, jobs) = await _main.Call("Couldn’t go back", c => c.GoBackAsync(room));
        if (ok && jobs is not null)
        {
            _main.Ui.Toast(Texts.WentBack(room, jobs.Count));
            await _main.ReloadAsync();
        }
    }
}
