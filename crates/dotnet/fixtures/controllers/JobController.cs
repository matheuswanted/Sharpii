using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Common.Responses;
using VendorSmart.Core.CRM.UseCases.Sales.JobDetails;
using VendorSmart.Core.CRM.UseCases.Sales.JobList;
using VendorSmart.Core.CRM.UseCases.Sales.VendorJobDetails;

namespace VendorSmart.Core.CRM.Endpoints;

[Route("v1/job")]
[ApiController]
public class JobController(IJobListService jobListService) : ControllerBase
{
    private readonly IJobListService _jobListService = jobListService;

    [HttpGet("sales")]
    [Authorize]
    [ProducesResponseType(typeof(Page<SalesJobSummaryView>), 200)]
    public async Task<VsApiResult<Page<SalesJobSummaryView>>> GetSalesJobs(
        [FromQuery] SearchOpenJobsQuery queries,
        [FromServices] SearchOpenJobsQueryHandler searchOpenJobsQueryHandler)
    {
        return await searchOpenJobsQueryHandler.Execute(queries);
    }

    [HttpGet()]
    [Authorize]
    [Route("{jobId}/status-logs")]
    [ProducesResponseType(typeof(ListView<JobStatusLogView>), 200)]
    public async Task<VsApiResult<ListView<JobStatusLogView>>> GetJobStatusLogs([FromRoute] long jobId)
    {
        return await _jobListService.GetJobStatusLogs(jobId);
    }

    [HttpPatch()]
    [Authorize]
    [Route("{jobId}/deal-owner")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> UpdateDealOwner([FromRoute] long jobId, [FromBody] UpdateDealOwner dealOwnerPatch)
    {

        return await _jobListService.UpdateDealOwner(jobId, dealOwnerPatch.DealOwnerId);
    }

    [HttpPatch()]
    [Authorize]
    [Route("{jobId}/status")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> UpdateJobStatus(
        [FromRoute] long jobId,
        [FromBody] UpdateJobStatusCommand jobStatus,
        [FromServices] UpdateJobStatusCommandHandler handler)
    {
        return await handler.ExecuteAsync(jobId, jobStatus);
    }



    [HttpPatch()]
    [Authorize]
    [Route("{jobId}/close")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> CloseJobReason(
        [FromRoute] long jobId,
        [FromBody] CloseJobCommand closeJob,
        [FromServices] CloseJobCommandHandler closeJobCommandHandler)
    {
        return await closeJobCommandHandler.Execute(jobId, closeJob);
    }

    [HttpDelete()]
    [Authorize]
    [Route("{jobId}/deal-owner")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> UnassignJobDealOwner([FromRoute] long jobId)
    {
        return await _jobListService.UnassignJobDealOwner(jobId);
    }

    [HttpPut]
    [Authorize]
    [Route("{jobId}/scope")]
    [ProducesResponseType(200)]
    public async Task<VsApiResult<None>> UpdateScope([FromRoute] long jobId, [FromBody] UpdateScopeCommand scope)
    {
        return await _jobListService.UpdateScopeFileId(jobId, scope);
    }
}
