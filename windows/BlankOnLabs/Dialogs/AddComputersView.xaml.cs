using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Threading;
using BlankOnLabs.Core;
using BlankOnLabs.ViewModels;
using CommunityToolkit.Mvvm.ComponentModel;
using CommunityToolkit.Mvvm.Input;

namespace BlankOnLabs.Dialogs;

public partial class AddComputersView : UserControl
{
    public AddComputersView()
    {
        InitializeComponent();
        Loaded += (_, _) => RoomBox.Focus();
    }
}

/// <summary>Adding computers (crates/gui/src/actions.rs, <c>add_computer</c>): choose a room, then show the PIN.</summary>
public sealed class AddComputersViewModel : ObservableObject
{
    private readonly MainViewModel _main;

    public AddComputersViewModel(MainViewModel main)
    {
        _main = main;
        _room = Texts.DefaultRoom(main.LastRoom, main.Data);
        StartCommand = new AsyncRelayCommand(StartAsync);
        StopCommand = new AsyncRelayCommand(StopAsync);
        CopyCommand = new RelayCommand(Copy);
        Refresh();
    }

    public string Intro => Texts.AddIntro;

    private string _room;
    public string Room { get => _room; set => SetProperty(ref _room, value); }

    private bool _isStarted;
    public bool IsStarted { get => _isStarted; private set => SetProperty(ref _isStarted, value); }

    private string _lead = "";
    public string Lead { get => _lead; private set => SetProperty(ref _lead, value); }

    private string _pin = "";
    public string Pin { get => _pin; private set => SetProperty(ref _pin, value); }

    private string _command = "";
    public string Command { get => _command; private set => SetProperty(ref _command, value); }

    private string _status = "";
    public string Status { get => _status; private set => SetProperty(ref _status, value); }

    public ICommand StartCommand { get; }
    public ICommand StopCommand { get; }
    public ICommand CopyCommand { get; }

    /// <summary>Shows whatever the master says, now and as it changes.</summary>
    public void Refresh()
    {
        if (_main.Data.Pin is { } p)
        {
            Lead = Texts.PinLead(p);
            Pin = Fmt.Pin(p.Pin);
            Command = Texts.EnrollCommand(p);
            Status = Texts.PinStatus(p);
            IsStarted = true;
        }
        else
        {
            IsStarted = false;
        }
    }

    private async Task StartAsync()
    {
        var r = Room.Trim();
        if (r.Length == 0)
        {
            return;
        }
        if (await _main.Call("Couldn’t start adding computers", c => c.StartPinAsync(r, 60)) is { Ok: true })
        {
            _main.LastRoom = r;
            await _main.ReloadAsync();
            Refresh();
        }
    }

    private async Task StopAsync()
    {
        if (await _main.Call("Couldn’t stop", c => c.StopPinAsync()))
        {
            await _main.ReloadAsync();
            Refresh();
        }
    }

    private void Copy()
    {
        try
        {
            Clipboard.SetText(Command);
            _main.Ui.Toast("Command copied");
        }
        catch (System.Runtime.InteropServices.ExternalException)
        {
            // The clipboard is busy (another program holds it); rare.
        }
    }
}

/// <summary>Shows the Add Computers dialog, refreshing every 500 ms.</summary>
public static class AddComputersDialog
{
    public static async Task ShowAsync(MainViewModel main)
    {
        var vm = new AddComputersViewModel(main);
        var view = new AddComputersView { DataContext = vm };
        var d = main.Ui.Dialogs.Create("Add Computers", view, null, close: "Done");
        var timer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(500) };
        timer.Tick += (_, _) => vm.Refresh();
        timer.Start();
        try
        {
            await d.ShowAsync();
        }
        finally
        {
            timer.Stop();
        }
    }
}
