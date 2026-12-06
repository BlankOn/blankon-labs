using System.Collections.ObjectModel;
using System.Windows.Controls;
using System.Windows.Threading;
using Blankonlabs.V1;
using BlankOnLabs.Core;
using BlankOnLabs.ViewModels;
using CommunityToolkit.Mvvm.ComponentModel;

namespace BlankOnLabs.Dialogs;

public partial class DeployProgressView : UserControl
{
    public DeployProgressView() => InitializeComponent();
}

/// <summary>A computer's line: its name, and how far it is.</summary>
public sealed record DeployComputerRow(string Name, string Subtitle, JobRowViewModel State);

/// <summary>Progress of one deploy, live (crates/gui/src/deploy.rs, <c>progress_dialog</c>).</summary>
public sealed class DeployProgressViewModel(MainViewModel main, long id) : ObservableObject
{
    private string _jobsKey = "";

    public string CanCloseNote => Texts.DeployCanClose;

    private string _title = "Deploy";
    public string Title { get => _title; private set => SetProperty(ref _title, value); }

    private double _progress;
    public double Progress { get => _progress; private set => SetProperty(ref _progress, value); }

    private bool _active;
    public bool Active { get => _active; private set => SetProperty(ref _active, value); }

    private bool _failed;
    public bool Failed { get => _failed; private set => SetProperty(ref _failed, value); }

    private string _message = "";
    public string Message { get => _message; private set => SetProperty(ref _message, value); }

    public ObservableCollection<DeployComputerRow> Computers { get; } = [];

    private bool _hasComputers;
    public bool HasComputers { get => _hasComputers; private set => SetProperty(ref _hasComputers, value); }

    public void Refresh()
    {
        if (main.Data.Deploy(id) is not { } d)
        {
            return;
        }
        Title = Fmt.DeployStateTitle(d);
        Progress = Math.Min(d.Percent, 100u);
        Active = Fmt.DeployIsActive(d);
        Failed = d.State == DeployState.Failed;
        Message = d.Message;

        var jobs = main.Data.DeployJobs(d);
        var key = string.Join(";", jobs.Select(j => $"{j.Id}{(int)j.State}{j.Percent}{j.Message}"));
        if (key == _jobsKey)
        {
            return;
        }
        _jobsKey = key;
        Computers.Clear();
        foreach (var j in jobs.OrderBy(j => j.NodeName, StringComparer.Ordinal))
        {
            Computers.Add(new DeployComputerRow(j.NodeName, Fmt.DeployJobSubtitle(j), JobRowViewModel.From(j)));
        }
        HasComputers = Computers.Count > 0;
    }
}

public static class DeployProgressDialog
{
    public static async Task ShowAsync(MainViewModel main, long id)
    {
        var vm = new DeployProgressViewModel(main, id);
        vm.Refresh();
        var d = main.Ui.Dialogs.Create("Deploy", new DeployProgressView { DataContext = vm }, null, close: "Close");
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
