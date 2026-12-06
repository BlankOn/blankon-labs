using System.Collections.ObjectModel;
using Blankonlabs.V1;
using BlankOnLabs.Core;
using CommunityToolkit.Mvvm.ComponentModel;

namespace BlankOnLabs.ViewModels;

/// <summary>A job's row: "pc-01 — Reset to local-baseline", "Running · 2 min ago · …".</summary>
public sealed record JobRowViewModel(string Title, string Subtitle, JobState State, uint Percent)
{
    public bool IsBusy => State is JobState.Running or JobState.Dispatched;
    public bool IsQueued => State == JobState.Queued;
    public bool IsDone => State == JobState.Succeeded;
    public bool IsFailed => State == JobState.Failed;
    public bool IsUnknown => State == JobState.Unspecified;
    /// <summary>Image installs report how far they are.</summary>
    public bool ShowProgress => State == JobState.Running && Percent > 0;
    public double Progress => Math.Min(Percent, 100u);
    public string PercentText => $"{Percent}%";
    public string StateTooltip => State switch
    {
        JobState.Queued => "Waiting for the computer",
        JobState.Succeeded => "Done",
        JobState.Failed => "Failed",
        JobState.Unspecified => "Unknown",
        _ => Fmt.StateTitle(State),
    };

    public static JobRowViewModel From(JobInfo j) => new(Fmt.JobRowTitle(j), Fmt.JobSubtitle(j), j.State, j.Percent);
}

/// <summary>The Jobs page: the newest 150 jobs.</summary>
public sealed class JobsViewModel(MainViewModel main) : ObservableObject
{
    public MainViewModel Main { get; } = main;

    public ObservableCollection<JobRowViewModel> Jobs { get; } = [];

    private bool _isEmpty = true;
    public bool IsEmpty { get => _isEmpty; private set => SetProperty(ref _isEmpty, value); }

    public void Update(LabData d)
    {
        var rows = d.Jobs.Take(150).Select(JobRowViewModel.From).ToList();
        // Records compare by value: only touch the list when something changed.
        if (!rows.SequenceEqual(Jobs))
        {
            Jobs.Clear();
            foreach (var r in rows)
            {
                Jobs.Add(r);
            }
        }
        IsEmpty = rows.Count == 0;
    }
}
