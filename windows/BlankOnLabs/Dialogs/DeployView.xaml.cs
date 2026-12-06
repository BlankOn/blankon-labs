using System.Windows.Controls;
using Blankonlabs.V1;
using BlankOnLabs.Core;
using BlankOnLabs.ViewModels;
using CommunityToolkit.Mvvm.ComponentModel;
using Wpf.Ui.Controls;

namespace BlankOnLabs.Dialogs;

public partial class DeployView : UserControl
{
    public DeployView() => InitializeComponent();
}

public sealed class RoomChoice(string name, string subtitle, bool isChecked, Action changed) : ObservableObject
{
    public string Name { get; } = name;
    public string Subtitle { get; } = subtitle;

    private bool _isChecked = isChecked;
    public bool IsChecked
    {
        get => _isChecked;
        set
        {
            if (SetProperty(ref _isChecked, value))
            {
                changed();
            }
        }
    }
}

/// <summary>The Deploy dialog (crates/gui/src/deploy.rs, <c>deploy_dialog</c>).</summary>
public sealed class DeployViewModel : ObservableObject
{
    public DeployViewModel(MainViewModel main, VmInfo vm)
    {
        Vm = vm.Name;
        var rooms = main.Data.Rooms();
        Rooms = rooms.Select(r => new RoomChoice(r, Fmt.DeployRoomSubtitle(main.Data.Room(r)),
            rooms.Count == 1 || r == main.LastRoom, () => Changed?.Invoke())).ToList();
        RunningNote = vm.State.IsOff() ? "" : Texts.DeployRunningNote(vm.Name);
    }

    public string Vm { get; }
    public string Intro => Texts.DeployIntro(Vm);
    public IReadOnlyList<RoomChoice> Rooms { get; }
    public IReadOnlyList<string> SwitchOptions { get; } = [Texts.SwitchNextRestart, Texts.SwitchNow];
    public string NowWarning => Texts.SwitchNowWarning;
    public string TestFirstTitle => Texts.TestFirstTitle;
    public string TestFirstSubtitle => Texts.TestFirstSubtitle;
    public string RunningNote { get; }

    private int _switchIndex = 1;
    public int SwitchIndex
    {
        get => _switchIndex;
        set
        {
            if (SetProperty(ref _switchIndex, value))
            {
                OnPropertyChanged(nameof(SwitchNow));
            }
        }
    }

    public bool SwitchNow => SwitchIndex == 1;

    private bool _testFirst;
    public bool TestFirst { get => _testFirst; set => SetProperty(ref _testFirst, value); }

    private bool _busy;
    public bool Busy { get => _busy; set => SetProperty(ref _busy, value); }

    private string _busyText = "";
    public string BusyText { get => _busyText; set => SetProperty(ref _busyText, value); }

    private string _problemTitle = "";
    public string ProblemTitle { get => _problemTitle; private set => SetProperty(ref _problemTitle, value); }

    private string _problemText = "";
    public string ProblemText { get => _problemText; private set => SetProperty(ref _problemText, value); }

    private bool _hasProblem;
    public bool HasProblem { get => _hasProblem; private set => SetProperty(ref _hasProblem, value); }

    public event Action? Changed;

    public bool CanDeploy => !Busy && Rooms.Any(r => r.IsChecked);

    public void ShowProblem(string message)
    {
        (ProblemTitle, ProblemText) = Texts.ExplainDeployFailure(Vm, message);
        HasProblem = true;
    }

    public DeployRequest Request()
    {
        var req = new DeployRequest { Vm = Vm, RebootNow = SwitchNow, TestFirst = TestFirst };
        req.Rooms.AddRange(Rooms.Where(r => r.IsChecked).Select(r => r.Name));
        return req;
    }
}

public static class DeployDialog
{
    public static async Task ShowAsync(MainViewModel main, string vmName)
    {
        if (main.Data.Vm(vmName) is not { } info)
        {
            return;
        }
        if (!string.IsNullOrEmpty(info.Busy))
        {
            main.Ui.Toast($"{vmName} is busy: {info.Busy}");
            return;
        }
        if (main.Data.LatestDeploy(vmName) is { } running && Fmt.DeployIsActive(running))
        {
            await DeployProgressDialog.ShowAsync(main, running.Id);
            return;
        }
        if (main.Data.Rooms().Count == 0)
        {
            main.Ui.Toast("Add computers first: there is no room to deploy to");
            return;
        }

        var vm = new DeployViewModel(main, info);
        var d = main.Ui.Dialogs.Create($"Deploy {vmName}", new DeployView { DataContext = vm }, "Deploy");
        d.IsPrimaryButtonEnabled = vm.CanDeploy;
        vm.Changed += () => d.IsPrimaryButtonEnabled = vm.CanDeploy;

        DeployInfo? started = null;
        var cts = new CancellationTokenSource();
        d.Closing += async (_, e) =>
        {
            if (started is not null)
            {
                return;
            }
            if (e.Result != ContentDialogResult.Primary)
            {
                // Cancel while preparing: stop waiting (a shutdown already sent stays sent).
                cts.Cancel();
                return;
            }
            e.Cancel = true;
            if (vm.Busy)
            {
                return;
            }
            var c = main.Client;
            if (c is null)
            {
                vm.ShowProblem("Not connected to the master.");
                return;
            }
            vm.Busy = true;
            d.IsPrimaryButtonEnabled = false;
            var req = vm.Request();
            try
            {
                started = await DeployFlow.PrepareAndDeployAsync(c, req, new Progress<string>(s => vm.BusyText = s), cts.Token);
                if (req.Rooms.Count > 0)
                {
                    main.LastRoom = req.Rooms[0];
                }
            }
            catch (MasterException ex)
            {
                vm.ShowProblem(ex.Message);
            }
            catch (OperationCanceledException)
            {
                return;
            }
            finally
            {
                vm.Busy = false;
                d.IsPrimaryButtonEnabled = vm.CanDeploy;
            }
            if (started is not null)
            {
                d.Hide(ContentDialogResult.Primary);
            }
        };
        await d.ShowAsync();
        if (started is not null)
        {
            await main.ReloadAsync();
            await DeployProgressDialog.ShowAsync(main, started.Id);
        }
    }
}
